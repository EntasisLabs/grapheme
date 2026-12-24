//! Independent CFG-wide MIR ownership, borrow, initialization, and escape verifier (RFC-0009 Hardening).
//!
//! Validates a [`MirFunction`] purely from its basic blocks, instructions, terminators,
//! parameters, and `return_on` provenance contract — without trusting HIR or frontend checks.
//!
//! Enforced invariants across the full control-flow graph (branches, merges, loop back-edges,
//! early returns, and `Unwind` error exits):
//! - `error[mir_invalid_cfg]`: unique block IDs, entry block `0` present, valid terminator targets.
//! - `error[mir_use_after_move]`: `Copy`, `Move`, `Borrow`, `AggregateBorrow`, or `Return` of an
//!   uninitialized, moved, maybe-moved (across branch joins / loop back-edges), or dropped slot.
//! - `error[mir_move_while_borrowed]`: moving a slot while any direct or transitive borrow targets it.
//! - `error[mir_aliasing_mut]`: aliasing an active `Mut` borrow (direct, transitive, or overlapping path).
//! - `error[mir_drop_while_borrowed]`: dropping or re-initializing a slot while any direct or transitive borrow targets it.
//! - `error[mir_invalid_release]`: releasing a borrow slot that is not active.
//! - `error[mir_unreleased_borrow]`: exiting a function with an unreleased non-returned borrow slot.
//! - `error[mir_leaked_slot]`: exiting a function (`Return`, `ReturnState`, or `Unwind`) with a live
//!   or maybe-moved owned local slot that was neither returned nor dropped.
//! - `error[mir_ref_escape]`: returning a borrow whose transitive provenance root is a local slot
//!   or a parameter not listed in `function.return_on`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use grapheme_artifact::{MirBlock, MirFunction, MirInst, MirOwnershipMode, MirTerminator};

use crate::error::GraphemeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Uninit,
    Live,
    Borrowed,
    Moved,
    MaybeMoved,
    Dropped,
}

impl SlotState {
    fn join(self, other: Self) -> Self {
        use SlotState::*;
        if self == other {
            return self;
        }
        match (self, other) {
            (Borrowed, _) | (_, Borrowed) => Borrowed,
            (Live, _) | (_, Live) | (MaybeMoved, _) | (_, MaybeMoved) => MaybeMoved,
            (Moved, Dropped) | (Dropped, Moved) | (Moved, Uninit) | (Uninit, Moved) => Moved,
            (Dropped, Uninit) | (Uninit, Dropped) => Dropped,
            _ => unreachable!("handled by equality or wildcard arms"),
        }
    }

    fn is_readable(self) -> bool {
        matches!(self, Self::Live | Self::Borrowed)
    }

    fn needs_drop_at_exit(self) -> bool {
        matches!(self, Self::Live | Self::MaybeMoved)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BorrowEdge {
    /// Immediate slot this borrow reads/mutates.
    direct_src: u32,
    /// Transitive backing root slot (owned local or function parameter).
    root_src: u32,
    /// Access mode on `direct_src`.
    direct_mode: MirOwnershipMode,
    /// Effective access mode on `root_src`.
    /// Mutably borrowing a `Read` view/ref-struct mutates the view binding itself (`direct_mode = Mut`),
    /// while keeping `root_mode = Read` on the underlying borrowed buffer.
    root_mode: MirOwnershipMode,
    /// Field projection path on `direct_src`.
    direct_path: Vec<String>,
    /// Field projection path relative to `root_src`.
    root_path: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveBorrow {
    edges: BTreeSet<BorrowEdge>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CfgState {
    slots: BTreeMap<u32, SlotState>,
    active_borrows: BTreeMap<u32, ActiveBorrow>,
}

impl CfgState {
    fn entry_for(function: &MirFunction) -> Self {
        let mut slots = BTreeMap::new();
        for (idx, param) in function.params.iter().enumerate() {
            let state = if param.is_ref {
                SlotState::Borrowed
            } else {
                SlotState::Live
            };
            slots.insert(idx as u32, state);
        }
        Self {
            slots,
            active_borrows: BTreeMap::new(),
        }
    }

    fn join(&self, other: &Self) -> Self {
        let mut slots = BTreeMap::new();
        let all_slots: BTreeSet<u32> = self
            .slots
            .keys()
            .chain(other.slots.keys())
            .copied()
            .collect();
        for slot in all_slots {
            let a = self.slots.get(&slot).copied().unwrap_or(SlotState::Uninit);
            let b = other.slots.get(&slot).copied().unwrap_or(SlotState::Uninit);
            slots.insert(slot, a.join(b));
        }

        let mut active_borrows = self.active_borrows.clone();
        for (&borrow_slot, other_borrow) in &other.active_borrows {
            active_borrows
                .entry(borrow_slot)
                .and_modify(|existing| existing.edges.extend(other_borrow.edges.iter().cloned()))
                .or_insert_with(|| other_borrow.clone());
        }

        Self {
            slots,
            active_borrows,
        }
    }

    /// Find any active borrow targeting `target_slot` directly or transitively.
    fn find_borrow_targeting(&self, target_slot: u32) -> Option<u32> {
        for (&borrow_slot, borrow) in &self.active_borrows {
            if borrow
                .edges
                .iter()
                .any(|e| e.direct_src == target_slot || e.root_src == target_slot)
            {
                return Some(borrow_slot);
            }
        }
        None
    }

    /// Find any active `Mut` borrow targeting `target_slot` directly or transitively.
    fn find_mut_borrow_targeting(&self, target_slot: u32) -> Option<u32> {
        for (&borrow_slot, borrow) in &self.active_borrows {
            if borrow.edges.iter().any(|e| {
                (e.direct_src == target_slot && e.direct_mode == MirOwnershipMode::Mut)
                    || (e.root_src == target_slot && e.root_mode == MirOwnershipMode::Mut)
            }) {
                return Some(borrow_slot);
            }
        }
        None
    }
}

fn mir_paths_overlap(a: &[String], b: &[String]) -> bool {
    let min_len = a.len().min(b.len());
    a[..min_len] == b[..min_len]
}

fn is_legacy_pipeline_function(function: &MirFunction) -> bool {
    let has_ownership_or_cfg = function.blocks.len() > 1
        || function.blocks.iter().any(|b| {
            !matches!(b.terminator, MirTerminator::ReturnState)
                || b.instructions.iter().any(|inst| {
                    matches!(
                        inst,
                        MirInst::SlotInit { .. }
                            | MirInst::Copy { .. }
                            | MirInst::Move { .. }
                            | MirInst::Borrow { .. }
                            | MirInst::AggregateBorrow { .. }
                            | MirInst::ReleaseBorrow { .. }
                            | MirInst::Drop { .. }
                    )
                })
        });
    !has_ownership_or_cfg
}

fn terminator_successors(term: &MirTerminator) -> Vec<u32> {
    match term {
        MirTerminator::Goto { target } => vec![*target],
        MirTerminator::Branch {
            then_block,
            else_block,
        } => vec![*then_block, *else_block],
        MirTerminator::Switch { targets } => targets.clone(),
        MirTerminator::ReturnState | MirTerminator::Return { .. } | MirTerminator::Unwind => {
            Vec::new()
        }
    }
}

/// Independently verify CFG well-formedness, ownership, transitive borrow provenance,
/// aliasing exclusivity, deterministic destruction, and return-escape safety for `function`.
pub fn verify_function(function: &MirFunction) -> Result<(), GraphemeError> {
    if function.blocks.is_empty() {
        return Err(GraphemeError::VerificationError(format!(
            "error[mir_invalid_cfg]: MIR function '{}' has no blocks",
            function.name
        )));
    }

    let mut blocks_by_id: BTreeMap<u32, &MirBlock> = BTreeMap::new();
    for block in &function.blocks {
        if blocks_by_id.insert(block.id, block).is_some() {
            return Err(GraphemeError::VerificationError(format!(
                "error[mir_invalid_cfg]: function '{}' has duplicate basic block id {}",
                function.name, block.id
            )));
        }
    }

    if !blocks_by_id.contains_key(&0) {
        return Err(GraphemeError::VerificationError(format!(
            "error[mir_invalid_cfg]: function '{}' is missing entry basic block 0",
            function.name
        )));
    }

    for block in &function.blocks {
        if let MirTerminator::Switch { targets } = &block.terminator
            && targets.is_empty()
        {
            return Err(GraphemeError::VerificationError(format!(
                "error[mir_invalid_cfg]: function '{}' block {} has Switch terminator with no targets",
                function.name, block.id
            )));
        }
        for target in terminator_successors(&block.terminator) {
            if !blocks_by_id.contains_key(&target) {
                return Err(GraphemeError::VerificationError(format!(
                    "error[mir_invalid_cfg]: function '{}' block {} branches to missing target block {}",
                    function.name, block.id, target
                )));
            }
        }
    }

    let strict_exit_leaks = !is_legacy_pipeline_function(function);

    // Forward fixed-point dataflow analysis over reachable basic blocks starting at entry block 0.
    let mut block_in: BTreeMap<u32, CfgState> = BTreeMap::new();
    let mut worklist: VecDeque<u32> = VecDeque::new();
    block_in.insert(0, CfgState::entry_for(function));
    worklist.push_back(0);

    while let Some(block_id) = worklist.pop_front() {
        let block = blocks_by_id[&block_id];
        let mut state = block_in[&block_id].clone();

        verify_block_instructions(function, block, &mut state)?;
        verify_block_terminator(function, block, &state, strict_exit_leaks)?;

        for succ in terminator_successors(&block.terminator) {
            match block_in.get(&succ) {
                None => {
                    block_in.insert(succ, state.clone());
                    worklist.push_back(succ);
                }
                Some(existing) => {
                    let joined = existing.join(&state);
                    if &joined != existing {
                        block_in.insert(succ, joined);
                        worklist.push_back(succ);
                    }
                }
            }
        }
    }

    Ok(())
}

fn verify_block_instructions(
    function: &MirFunction,
    block: &MirBlock,
    state: &mut CfgState,
) -> Result<(), GraphemeError> {
    for inst in &block.instructions {
        match inst {
            MirInst::SlotInit { slot } => {
                if let Some(borrow_slot) = state.find_borrow_targeting(*slot) {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_drop_while_borrowed]: function '{}' block {} re-initializes slot {} while borrow slot {} is active",
                        function.name, block.id, slot, borrow_slot
                    )));
                }
                state.slots.insert(*slot, SlotState::Live);
            }
            MirInst::Copy { dst, src } => {
                let src_state = state.slots.get(src).copied().unwrap_or(SlotState::Uninit);
                if !src_state.is_readable() {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_use_after_move]: function '{}' block {} copies from unusable ({:?}) slot {}",
                        function.name, block.id, src_state, src
                    )));
                }
                if let Some(borrow_slot) = state.find_mut_borrow_targeting(*src) {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_aliasing_mut]: function '{}' block {} copies slot {} while mutable borrow slot {} is active",
                        function.name, block.id, src, borrow_slot
                    )));
                }
                if *dst != *src
                    && let Some(borrow_slot) = state.find_borrow_targeting(*dst)
                {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_drop_while_borrowed]: function '{}' block {} overwrites slot {} while borrow slot {} is active",
                        function.name, block.id, dst, borrow_slot
                    )));
                }
                state.slots.insert(*dst, SlotState::Live);
            }
            MirInst::Move { dst, src } => {
                let src_state = state.slots.get(src).copied().unwrap_or(SlotState::Uninit);
                if src_state != SlotState::Live {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_use_after_move]: function '{}' block {} moves from unusable ({:?}) slot {}",
                        function.name, block.id, src_state, src
                    )));
                }
                if let Some(borrow_slot) = state.find_borrow_targeting(*src) {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_move_while_borrowed]: function '{}' block {} moves slot {} while borrow slot {} is active",
                        function.name, block.id, src, borrow_slot
                    )));
                }
                if *dst != *src
                    && let Some(borrow_slot) = state.find_borrow_targeting(*dst)
                {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_drop_while_borrowed]: function '{}' block {} moves into slot {} while borrow slot {} is active",
                        function.name, block.id, dst, borrow_slot
                    )));
                }
                state.slots.insert(*src, SlotState::Moved);
                state.slots.insert(*dst, SlotState::Live);
            }
            MirInst::Borrow {
                dst,
                src,
                mode,
                path,
            } => {
                let src_state = state.slots.get(src).copied().unwrap_or(SlotState::Uninit);
                if !src_state.is_readable() {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_use_after_move]: function '{}' block {} borrows from unusable ({:?}) slot {}",
                        function.name, block.id, src_state, src
                    )));
                }
                if *dst != *src
                    && let Some(borrow_slot) = state.find_borrow_targeting(*dst)
                {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_drop_while_borrowed]: function '{}' block {} overwrites slot {} while borrow slot {} is active",
                        function.name, block.id, dst, borrow_slot
                    )));
                }

                // Compute new borrow's direct + transitive edges.
                let new_edges: BTreeSet<BorrowEdge> =
                    if let Some(parent) = state.active_borrows.get(src) {
                        parent
                            .edges
                            .iter()
                            .map(|pe| {
                                let mut root_path = pe.root_path.clone();
                                root_path.extend(path.iter().cloned());
                                let root_mode = if pe.root_mode == MirOwnershipMode::Mut
                                    && *mode == MirOwnershipMode::Mut
                                {
                                    MirOwnershipMode::Mut
                                } else {
                                    MirOwnershipMode::Read
                                };
                                BorrowEdge {
                                    direct_src: *src,
                                    root_src: pe.root_src,
                                    direct_mode: *mode,
                                    root_mode,
                                    direct_path: path.clone(),
                                    root_path,
                                }
                            })
                            .collect()
                    } else {
                        let mut set = BTreeSet::new();
                        set.insert(BorrowEdge {
                            direct_src: *src,
                            root_src: *src,
                            direct_mode: *mode,
                            root_mode: *mode,
                            direct_path: path.clone(),
                            root_path: path.clone(),
                        });
                        set
                    };

                // Check aliasing exclusivity against every other active borrow (direct AND transitive).
                let is_reborrow = state.active_borrows.contains_key(src);
                for (&other_slot, other_borrow) in &state.active_borrows {
                    if other_slot == *dst {
                        continue;
                    }
                    // A reborrow derived from `src` is permitted to stack over its immediate parent `src`.
                    if is_reborrow && other_slot == *src {
                        continue;
                    }
                    for new_edge in &new_edges {
                        for existing_edge in &other_borrow.edges {
                            let direct_conflict = existing_edge.direct_src == new_edge.direct_src
                                && mir_paths_overlap(
                                    &existing_edge.direct_path,
                                    &new_edge.direct_path,
                                )
                                && (new_edge.direct_mode == MirOwnershipMode::Mut
                                    || existing_edge.direct_mode == MirOwnershipMode::Mut);

                            let root_conflict = existing_edge.root_src == new_edge.root_src
                                && mir_paths_overlap(&existing_edge.root_path, &new_edge.root_path)
                                && (new_edge.root_mode == MirOwnershipMode::Mut
                                    || existing_edge.root_mode == MirOwnershipMode::Mut);

                            if direct_conflict || root_conflict {
                                return Err(GraphemeError::VerificationError(format!(
                                    "error[mir_aliasing_mut]: function '{}' block {} creates conflicting {:?} borrow slot {} on slot {} while borrow slot {} is active",
                                    function.name, block.id, mode, dst, src, other_slot
                                )));
                            }
                        }
                    }
                }

                state
                    .active_borrows
                    .insert(*dst, ActiveBorrow { edges: new_edges });
                state.slots.insert(*dst, SlotState::Borrowed);
            }
            MirInst::AggregateBorrow { dst, sources } => {
                if sources.is_empty() {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_invalid_cfg]: function '{}' block {} has AggregateBorrow on slot {} with no sources",
                        function.name, block.id, dst
                    )));
                }
                if let Some(borrow_slot) = state.find_borrow_targeting(*dst) {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_drop_while_borrowed]: function '{}' block {} overwrites slot {} while borrow slot {} is active",
                        function.name, block.id, dst, borrow_slot
                    )));
                }

                let mut edges = BTreeSet::new();
                for &src in sources {
                    let src_state = state.slots.get(&src).copied().unwrap_or(SlotState::Uninit);
                    if !src_state.is_readable() {
                        return Err(GraphemeError::VerificationError(format!(
                            "error[mir_use_after_move]: function '{}' block {} AggregateBorrow reads unusable ({:?}) slot {}",
                            function.name, block.id, src_state, src
                        )));
                    }
                    if let Some(borrow_slot) = state.find_mut_borrow_targeting(src)
                        && borrow_slot != src
                    {
                        return Err(GraphemeError::VerificationError(format!(
                            "error[mir_aliasing_mut]: function '{}' block {} AggregateBorrow reads slot {} while mutable borrow slot {} is active",
                            function.name, block.id, src, borrow_slot
                        )));
                    }
                    if let Some(parent) = state.active_borrows.get(&src) {
                        for pe in &parent.edges {
                            edges.insert(BorrowEdge {
                                direct_src: src,
                                root_src: pe.root_src,
                                direct_mode: MirOwnershipMode::Read,
                                root_mode: MirOwnershipMode::Read,
                                direct_path: Vec::new(),
                                root_path: pe.root_path.clone(),
                            });
                        }
                    } else {
                        edges.insert(BorrowEdge {
                            direct_src: src,
                            root_src: src,
                            direct_mode: MirOwnershipMode::Read,
                            root_mode: MirOwnershipMode::Read,
                            direct_path: Vec::new(),
                            root_path: Vec::new(),
                        });
                    }
                }

                state.active_borrows.insert(*dst, ActiveBorrow { edges });
                state.slots.insert(*dst, SlotState::Borrowed);
            }
            MirInst::ReleaseBorrow { slot } => {
                if state.active_borrows.remove(slot).is_none() {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_invalid_release]: function '{}' block {} releases borrow slot {} which is not active",
                        function.name, block.id, slot
                    )));
                }
                state.slots.insert(*slot, SlotState::Dropped);
            }
            MirInst::Drop { slot } => {
                if let Some(borrow_slot) = state.find_borrow_targeting(*slot) {
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_drop_while_borrowed]: function '{}' block {} drops slot {} while borrow slot {} is active",
                        function.name, block.id, slot, borrow_slot
                    )));
                }
                state.slots.insert(*slot, SlotState::Dropped);
            }
            MirInst::Call { .. }
            | MirInst::BranchCall { .. }
            | MirInst::MatchCall { .. }
            | MirInst::UsingEnter { .. }
            | MirInst::UsingExit { .. }
            | MirInst::DataQuery { .. }
            | MirInst::DataMutation { .. } => {}
        }
    }
    Ok(())
}

fn verify_block_terminator(
    function: &MirFunction,
    block: &MirBlock,
    state: &CfgState,
    strict_exit_leaks: bool,
) -> Result<(), GraphemeError> {
    let ret_slot = match &block.terminator {
        MirTerminator::Goto { .. }
        | MirTerminator::Branch { .. }
        | MirTerminator::Switch { .. } => return Ok(()),
        MirTerminator::Return { slot } => *slot,
        MirTerminator::ReturnState | MirTerminator::Unwind => None,
    };

    let param_count = function.params.len() as u32;

    // Validate returned slot readability & provenance escape contract (`on <param>`).
    if let Some(ret) = ret_slot {
        let ret_state = state.slots.get(&ret).copied().unwrap_or(SlotState::Uninit);
        if !ret_state.is_readable() {
            return Err(GraphemeError::VerificationError(format!(
                "error[mir_use_after_move]: function '{}' block {} returns unusable ({:?}) slot {}",
                function.name, block.id, ret_state, ret
            )));
        }

        if let Some(borrow) = state.active_borrows.get(&ret) {
            for edge in &borrow.edges {
                let valid_anchor = edge.root_src < param_count
                    && function
                        .params
                        .get(edge.root_src as usize)
                        .is_some_and(|p| function.return_on.contains(&p.name));
                if !valid_anchor {
                    let root_desc = function
                        .params
                        .get(edge.root_src as usize)
                        .map(|p| format!("parameter '{}'", p.name))
                        .unwrap_or_else(|| format!("local slot {}", edge.root_src));
                    return Err(GraphemeError::VerificationError(format!(
                        "error[mir_ref_escape]: function '{}' block {} returns borrow slot {} rooted at {} which is not anchored in `on` ({:?})",
                        function.name, block.id, ret, root_desc, function.return_on
                    )));
                }
            }
        } else if ret < param_count
            && function
                .params
                .get(ret as usize)
                .is_some_and(|p| p.is_ref && !function.return_on.contains(&p.name))
        {
            let pname = &function.params[ret as usize].name;
            return Err(GraphemeError::VerificationError(format!(
                "error[mir_ref_escape]: function '{}' block {} returns ref parameter '{}' not anchored in `on` ({:?})",
                function.name, block.id, pname, function.return_on
            )));
        }
    }

    // All non-returned borrows must have been explicitly released on every exit path.
    if let Some((&borrow_slot, borrow)) = state
        .active_borrows
        .iter()
        .find(|(s, _)| Some(**s) != ret_slot)
    {
        let target = borrow
            .edges
            .iter()
            .next()
            .map(|e| e.root_src)
            .unwrap_or(borrow_slot);
        return Err(GraphemeError::VerificationError(format!(
            "error[mir_unreleased_borrow]: function '{}' exits block {} with unreleased borrow slot {} rooted at slot {}",
            function.name, block.id, borrow_slot, target
        )));
    }

    // All non-returned owned local slots (`>= param_count`) must be dropped/moved on every exit path
    // (including early `Return` and `Unwind` error paths!).
    if strict_exit_leaks {
        for (&slot, &slot_state) in &state.slots {
            if slot >= param_count && Some(slot) != ret_slot && slot_state.needs_drop_at_exit() {
                return Err(GraphemeError::VerificationError(format!(
                    "error[mir_leaked_slot]: function '{}' exits block {} via {:?} with undropped ({:?}) local slot {}",
                    function.name, block.id, block.terminator, slot_state, slot
                )));
            }
        }
    }

    Ok(())
}
