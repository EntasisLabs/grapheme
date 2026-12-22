use std::fs;
use std::process::Command;

use serde_json::Value as JsonValue;

fn grapheme_bin() -> &'static str {
    env!("CARGO_BIN_EXE_grapheme")
}

#[test]
fn cli_verify_and_test_end_to_end() {
    let dir = std::env::temp_dir().join(format!("grapheme-cli-verify-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");

    let lib_file = dir.join("wallet.gr");
    fs::write(
        &lib_file,
        r#"
state Wallet {
    balance: Int = 0
}

mutation Deposit($amount: Int) on Wallet -> Wallet {
    apply {
        balance: $state.balance + $amount
    }
}

query Clamp(n: Int) {
    assert n >= 0, "n must be non-negative"
    if n > 100 {
        return 100
    }
    return n
}
"#,
    )
    .expect("write wallet.gr");

    let spec_file = dir.join("wallet.spec.gr");
    fs::write(
        &spec_file,
        r#"
import { Wallet, Deposit, Clamp } from "./wallet.gr"

proof ClampSafe on Clamp {
    pure
    terminates
    never_throws
    requires n >= 0
    ensures result >= 0 && result <= 100
}

test ClampCapsAt100 on Clamp {
    let a = run(n: 42)
    assert a == 42
    let b = run(n: 999)
    assert b == 100
    assert fails run(n: -5)
}

test WalletDeposits on Wallet {
    given { balance: 10 }
    run Deposit(amount: 25)
    assert state.balance == 35
}
"#,
    )
    .expect("write wallet.spec.gr");

    // 1. `grapheme verify <dir> --json` passes across directory discovery with imports.
    let verify_out = Command::new(grapheme_bin())
        .args(["verify", dir.to_str().unwrap(), "--json"])
        .output()
        .expect("run grapheme verify");
    assert!(
        verify_out.status.success(),
        "verify should succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_json: JsonValue =
        serde_json::from_slice(&verify_out.stdout).expect("parse verify json");
    assert_eq!(verify_json["passed"], true);
    assert_eq!(verify_json["total_proofs"], 1);
    assert_eq!(verify_json["passed_proofs"], 1);

    // 2. `grapheme test <spec_file> --json` runs both tests and proofs.
    let test_out = Command::new(grapheme_bin())
        .args(["test", spec_file.to_str().unwrap(), "--json"])
        .output()
        .expect("run grapheme test");
    assert!(
        test_out.status.success(),
        "test should succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
    let test_json: JsonValue = serde_json::from_slice(&test_out.stdout).expect("parse test json");
    assert_eq!(test_json["passed"], true);
    assert_eq!(test_json["total_tests"], 2);
    assert_eq!(test_json["passed_tests"], 2);
    assert_eq!(test_json["total_proofs"], 1);
    assert_eq!(test_json["passed_proofs"], 1);

    // 3. `--tests-only` skips proofs; `--filter` narrows execution.
    let tests_only = Command::new(grapheme_bin())
        .args([
            "test",
            spec_file.to_str().unwrap(),
            "--tests-only",
            "--filter",
            "Wallet",
            "--json",
        ])
        .output()
        .expect("run grapheme test --tests-only");
    assert!(tests_only.status.success());
    let to_json: JsonValue = serde_json::from_slice(&tests_only.stdout).expect("parse json");
    assert_eq!(to_json["total_tests"], 1);
    assert_eq!(to_json["total_proofs"], 0);

    // 4. Failing proof fails `grapheme verify`, but `grapheme compile` still succeeds
    // (proofs run on `grapheme verify` / `grapheme test` only).
    let bad_file = dir.join("broken_proof.gr");
    fs::write(
        &bad_file,
        r#"
query Identity(x: Int) {
    let y = x
    return y
}

proof BrokenPostcondition on Identity {
    ensures result >= 0
}
"#,
    )
    .expect("write broken_proof.gr");

    let compile_out = Command::new(grapheme_bin())
        .args(["compile", bad_file.to_str().unwrap(), "--emit", "mir"])
        .output()
        .expect("run grapheme compile");
    assert!(
        compile_out.status.success(),
        "compile must not block on failing proof:\nstderr: {}",
        String::from_utf8_lossy(&compile_out.stderr)
    );

    let bad_verify = Command::new(grapheme_bin())
        .args(["verify", bad_file.to_str().unwrap()])
        .output()
        .expect("run grapheme verify on broken proof");
    assert!(
        !bad_verify.status.success(),
        "broken proof must fail verify"
    );
    let bad_stdout = String::from_utf8_lossy(&bad_verify.stdout);
    assert!(
        bad_stdout.contains("REFUTED"),
        "expected REFUTED in output, got:\n{bad_stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}
