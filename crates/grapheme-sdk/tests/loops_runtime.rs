use grapheme_sdk::{GraphemeEngine, TestRunOptions};

#[test]
fn for_loops_ranges_collections_and_break_continue_execute() {
    let source = r#"
query TestForLoops() -> Int {
    let xs: [Int] = [10, 20, 30, 40]
    let mut sum: Int = 0
    for x in xs {
        if x == 20 {
            continue
        }
        sum += x
        if x == 30 {
            break
        }
    }
    // sum == 10 + 30 == 40

    let mut idx_sum: Int = 0
    for x, i in xs {
        idx_sum += x * i
    }
    // idx_sum == 0 + 20 + 60 + 120 == 200

    let words: [String] = ["hi", "rust"]
    let mut ref_len: Int = 0
    for ref w in words {
        ref_len += w.len()
    }
    // ref_len == 6

    let m: Map<String, Int> = Map { "a": 3, "b": 7 }
    let mut map_sum: Int = 0
    for (k, v) in m {
        map_sum += k.len() + v
    }
    // map_sum == (1 + 3) + (1 + 7) == 12

    let s: Set<Int> = Set [2, 4, 6]
    let mut set_sum: Int = 0
    for v in s {
        set_sum += v
    }
    // set_sum == 12

    let mut alpha_count: Int = 0
    for ch in "a1b2c" {
        if ch.is_ascii_alpha() {
            alpha_count += 1
        }
    }
    // alpha_count == 3

    let mut excl_sum: Int = 0
    for i in 1..5 {
        excl_sum += i
    }
    // excl_sum == 1+2+3+4 == 10

    let mut incl_sum: Int = 0
    for i in 1..=5 {
        incl_sum += i
    }
    // incl_sum == 1+2+3+4+5 == 15

    return sum + idx_sum + ref_len + map_sum + set_sum + alpha_count + excl_sum + incl_sum
}

test ForLoopsRun {
    let total = run TestForLoops()
    assert total == 298
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine.run_tests_source(source, &TestRunOptions::all())
        .expect("for loops test should compile and run");
    assert!(report.passed, "test report failed:\n{report:#?}");
}

#[test]
fn max_directive_caps_loop_and_while_cleanly_including_zero_and_negative() {
    let source = r#"
query CapLoop(limit: Int) -> Int {
    let mut count: Int = 0
    @max(limit)
    loop {
        count += 1
    }
    return count
}

query CapWhile(limit: Int) -> Int {
    let mut count: Int = 0
    @max(limit)
    while true {
        count += 1
    }
    return count
}

query EarlyBreakUnderCap(limit: Int) -> Int {
    let mut count: Int = 0
    @max(limit)
    loop {
        count += 1
        if count == 3 {
            break
        }
    }
    return count
}

proof CapLoopTerminates on CapLoop {
    terminates
}

proof CapWhileTerminates on CapWhile {
    terminates
}

test MaxCaps {
    let r1 = run CapLoop(limit: 4)
    assert r1 == 4
    let r2 = run CapLoop(limit: 0)
    assert r2 == 0
    let r3 = run CapLoop(limit: -7)
    assert r3 == 0
    let r4 = run CapWhile(limit: 3)
    assert r4 == 3
    let r5 = run CapWhile(limit: 0)
    assert r5 == 0
    let r6 = run EarlyBreakUnderCap(limit: 100)
    assert r6 == 3
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine.run_tests_source(source, &TestRunOptions::all())
        .expect("@max tests should compile and run");
    assert!(report.passed, "test report failed:\n{report:#?}");
}

#[test]
fn mini_grapheme_lexer_end_to_end_self_hosting_milestone() {
    let source = r#"
contract Cursor {
    query Peek() on ref Self -> Char?
    query Advance() on mut Self -> Char?

    proof {
        pure Peek
        forbids net, fs
    }
}

enum Token {
    KwLet,
    Ident(String),
    Number(String),
    Plus,
    Equals,
    Semi
}

struct Lexer {
    source: String
    pos: Int
}

sign Cursor for Lexer {
    query Peek() on ref Self -> Char? {
        return self.source.char_at(self.pos)
    }

    query Advance() on mut Self -> Char? {
        let ch = self.source.char_at(self.pos)
        self.pos += 1
        return ch
    }
}

query TokenLabel(tok: ref Token) -> String {
    return match tok {
        Token::KwLet => "KW(let)",
        Token::Ident(name) => "ID(" + name + ")",
        Token::Number(digits) => "NUM(" + digits + ")",
        Token::Plus => "PLUS",
        Token::Equals => "EQ",
        Token::Semi => "SEMI"
    }
}

query LexAll(src: String) -> [String] {
    let mut lex = Lexer { source: src, pos: 0 }
    let mut tokens: [Token] = []
    let bound = lex.source.len() + 1

    @max(bound)
    loop {
        match lex.Peek() {
            None => { break },
            ' ' | '\t' | '\n' | '\r' => {
                lex.Advance()
                continue
            },
            '+' => {
                lex.Advance()
                tokens = tokens.push(Token::Plus)
            },
            '=' => {
                lex.Advance()
                tokens = tokens.push(Token::Equals)
            },
            ';' => {
                lex.Advance()
                tokens = tokens.push(Token::Semi)
            },
            _ => {
                let start = lex.pos
                let first = lex.Advance()
                if first is None {
                    break
                }
                if first.is_ascii_digit() {
                    @max(bound)
                    loop {
                        let next = lex.Peek()
                        if next is None {
                            break
                        }
                        if next.is_ascii_digit() {
                            lex.Advance()
                        } else {
                            break
                        }
                    }
                    let num_text = lex.source.slice_chars(start, lex.pos)
                    tokens = tokens.push(Token::Number(num_text))
                } else {
                    @max(bound)
                    loop {
                        let next = lex.Peek()
                        if next is None {
                            break
                        }
                        if next.is_ascii_alnum() {
                            lex.Advance()
                        } else {
                            break
                        }
                    }
                    let word = lex.source.slice_chars(start, lex.pos)
                    let tok = match word {
                        "let" => Token::KwLet,
                        _ => Token::Ident(word)
                    }
                    tokens = tokens.push(tok)
                }
            }
        }
    }

    let mut out: [String] = []
    for ref tok in tokens {
        out = out.push(TokenLabel(tok: tok))
    }
    return out
}

proof LexAllTerminates on LexAll {
    terminates
}

test MiniGraphemeLexer {
    let toks = run LexAll(src: "let x = 42 + 7;")
    assert toks == ["KW(let)", "ID(x)", "EQ", "NUM(42)", "PLUS", "NUM(7)", "SEMI"]
    assert "grapheme".slice_chars(0, 4) == "grap"
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine.run_tests_source(source, &TestRunOptions::all())
        .expect("mini grapheme lexer should compile and run");
    assert!(report.passed, "mini lexer report failed:\n{report:#?}");
}
