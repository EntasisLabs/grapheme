use grapheme_sdk::{GraphemeEngine, TestRunOptions};

#[test]
fn contracts_sign_multi_sign_derives_and_generic_cursor_execute_end_to_end() {
    let source = r#"
contract Display {
    query Format() on ref Self -> String
}

contract Debug: Display {
    query Inspect() on ref Self -> String {
        return self.Format()
    }
}

contract Clone {
    query Clone() on ref Self -> Self
}

contract Cursor {
    query Peek() on ref Self -> Char?
    query Advance() on mut Self -> Char?

    proof {
        pure Peek
        forbids net, fs
    }
}

contract Into<U> {
    query Convert() on Self -> U
}

contract Alpha {
    query Tag() on ref Self -> String
}

contract Beta {
    query Tag() on ref Self -> String
}

@sign(Debug, Display { field: "pos" })
struct Parser {
    source: String
    pos: Int
}

on Parser {
    query New(source: String) -> Self {
        return Parser { source: move source, pos: 0 }
    }

    query Pos() on ref Self -> Int {
        return self.pos
    }
}

sign Cursor for Parser {
    query Peek() on ref Self -> Char? {
        return self.source.char_at(self.pos)
    }

    query Advance() on mut Self -> Char? {
        let ch = self.source.char_at(self.pos)
        self.pos += 1
        return ch
    }
}

query Read<T: Cursor>() on ref T -> Char? {
    return self.Peek()
}

query Step<T: Cursor>() on mut T -> Char? {
    return self.Advance()
}

struct Token {
    text: String
    line: Int
}

on Token {
    query New(text: String, line: Int) -> Self {
        return Token { text: move text, line: line }
    }
}

on Token sign Debug, Clone, Display {
    query Format() on ref Self -> String {
        return self.text + "@" + self.line.to_string()
    }

    query Clone() on ref Self -> Self {
        return Token { text: self.text, line: self.line }
    }
}

sign Into<String> for Token {
    query Convert() on Self -> String {
        return self.text
    }
}

sign Alpha for Token {
    query Tag() on ref Self -> String {
        return "A:" + self.text
    }
}

sign Beta for Token {
    query Tag() on ref Self -> String {
        return "B:" + self.text
    }
}

struct Spanned<T> {
    value: T
    offset: Int
}

on<T: Display> Spanned<T> sign Display, Debug {
    query Format() on ref Self -> String {
        return self.value.Format() + "+" + self.offset.to_string()
    }
}

@sign(Display, Debug, Clone)
enum Kind {
    Eof,
    Ident(String),
    Num { value: Int },
}

query RunParserFlow() -> String {
    let mut p = Parser::New("xyz")
    let c0 = p.Read() ?? '?'
    let c1 = p.Advance() ?? '?'
    let c2 = p.Step() ?? '?'
    let c3 = p.Peek() ?? '?'
    let f = p.Format()
    let d = p.Inspect()
    return c0.to_string() + c1.to_string() + c2.to_string() + c3.to_string() + ":" + f + ":" + d
}

query RunMultiSignAndGenericFlow() -> String {
    let tok = Token::New("fn", 7)
    let copy = tok.Clone()
    let sp = Spanned { value: copy, offset: 12 }
    let a = Alpha::Tag(ref tok)
    let b = Beta::Tag(ref tok)
    let s1 = sp.Format()
    let s2 = sp.Inspect()
    let raw = tok.Convert()
    let k1 = Kind::Ident("foo")
    let k2 = Kind::Num { value: 42 }
    let k3 = k2.Clone()
    return a + "|" + b + "|" + s1 + "|" + s2 + "|" + raw + "|" + k1.Format() + "|" + k3.Inspect()
}

test rfc0011_runtime {
    let r1 = run RunParserFlow()
    assert r1 == "xxyz:2:2"
    let r2 = run RunMultiSignAndGenericFlow()
    assert r2 == "A:fn|B:fn|fn@7+12|fn@7+12|fn|Kind::Ident(foo)|Kind::Num { value: 42 }"
}
"#;

    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("RFC-0011 runtime showcase should compile and execute cleanly");
    let tests = report.tests.expect("test results should be present");
    assert_eq!(tests.failed_count, 0, "unexpected failures: {tests:#?}");
    assert_eq!(tests.passed_count, 1);
}
