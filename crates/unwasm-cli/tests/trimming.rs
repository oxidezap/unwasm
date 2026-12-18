//! The trimming combination, end to end through the binary: `--bare`
//! with `--offsets` writes only the asked-for bodies, beside a map from
//! their lines back to the wasm bytes.

use std::path::PathBuf;
use std::process::Command;

const SAMPLE: &str = r#"(module
    (import "env" "log" (func (param i32)))
    (memory (export "memory") 1)
    (data (i32.const 100) "first_function: here\00")
    (type $unary (func (param i32) (result i32)))
    (func (export "first") (param i32) (result i32)
        i32.const 100 call 0
        local.get 0 i32.const 2 i32.mul)
    (func (export "second") (param i32) (result i32)
        i32.const 4096 i32.const 7 i32.store
        local.get 0 i32.const 3 i32.mul)
    (func (export "third") (result i32) i32.const 777001))"#;

fn scratch(name: &str) -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("../../target/unwasm-cli-tests");
    path.push(name);
    path.push(format!("p{}", std::process::id()));
    std::fs::create_dir_all(&path).expect("creating scratch");
    path
}

#[test]
fn bare_with_offsets_writes_only_the_asked_for_bodies_and_their_map() {
    assert!(
        Command::new("wasm-tools")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success()),
        "wasm-tools is required by this test and is not runnable"
    );
    let dir = scratch("bare-offsets");
    let wat = dir.join("sample.wat");
    let wasm_path = dir.join("sample.wasm");
    std::fs::write(&wat, SAMPLE).expect("writing fixture");
    let assembled = Command::new("wasm-tools")
        .arg("parse")
        .arg(&wat)
        .arg("-o")
        .arg(&wasm_path)
        .output()
        .expect("running wasm-tools");
    assert!(
        assembled.status.success(),
        "{}",
        String::from_utf8_lossy(&assembled.stderr)
    );
    let wasm = std::fs::read(&wasm_path).expect("reading module");

    let slice = dir.join("slice.rs");
    let out = Command::new(env!("CARGO_BIN_EXE_unwasm"))
        .arg("decompile")
        .arg(&wasm_path)
        .arg("--only")
        .arg("1,2")
        .arg("--bare")
        .arg("--offsets")
        .arg("-o")
        .arg(&slice)
        .output()
        .expect("running unwasm");
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let summary = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        summary.contains("2 bodies of 3 functions, no stubs"),
        "{summary}"
    );
    assert!(
        summary.contains("plus"),
        "the map beside the slice is said: {summary}"
    );

    let code = std::fs::read_to_string(&slice).expect("reading slice");
    assert!(code.contains("wrapping_mul(2i32)"), "first body: {code}");
    assert!(code.contains("wrapping_mul(3i32)"), "second body: {code}");
    assert!(
        !code.contains("777001") && !code.contains("f3"),
        "third function is absent, body and all:\n{code}"
    );
    assert!(
        code.lines().count() < 120,
        "a slice, not the module with stubs: {} lines",
        code.lines().count()
    );

    let map_path = dir.join("offsets.json");
    let map = std::fs::read_to_string(&map_path).expect("offsets beside the slice");
    assert!(map.contains("\"index\": 1"), "{map}");
    assert!(map.contains("\"index\": 2"), "{map}");
    assert!(
        !map.contains("\"index\": 3"),
        "no span for a function not written:\n{map}"
    );
    assert!(
        map.contains("\"file\": \"slice.rs\""),
        "the map names the file written:\n{map}"
    );
    assert!(!map.contains("mod.rs"), "not a file never written:\n{map}");
    assert_eq!(map.matches('{').count(), map.matches('}').count(), "{map}");

    // Every span lands inside the file, and the store's span ends with the
    // i32.store encoding.
    let numbers = |entry: &str| -> Vec<usize> {
        entry
            .trim_matches(['[', ']'])
            .split(", ")
            .map(|n| n.trim().parse().expect("a number"))
            .collect()
    };
    let mut checked = 0;
    let bytes = map.as_bytes();
    let mut at = 0;
    while at + 1 < bytes.len() {
        if bytes[at] == b'[' && bytes[at + 1].is_ascii_digit() {
            let Some(close) = map[at..].find(']') else {
                break;
            };
            let inside = &map[at + 1..at + close];
            let span = numbers(&format!("[{inside}]"));
            assert_eq!(span.len(), 3, "span [{inside}]");
            let (line, offset, length) = (span[0], span[1], span[2]);
            assert!(
                line >= 1 && offset + length <= wasm.len(),
                "span [{line}, {offset}, {length}]"
            );
            checked += 1;
            at += close;
        }
        at += 1;
    }
    assert!(checked >= 2, "spans were checked: {checked}");
    // The line holding the store maps back to bytes ending in 0x36 02 00.
    let store_line = code
        .lines()
        .position(|line| line.contains("store32"))
        .expect("the store is in the slice")
        + 1;
    let needle = format!("[{store_line}, ");
    let at = map
        .find(&needle)
        .unwrap_or_else(|| panic!("line {store_line} is mapped:\n{map}"));
    let entry = &map[at + 1..];
    let entry = &entry[..entry.find(']').expect("closed")];
    let span = numbers(entry);
    let bytes = &wasm[span[1]..span[1] + span[2]];
    assert_eq!(
        &bytes[bytes.len() - 3..],
        &[0x36, 0x02, 0x00],
        "i32.store at the end: {bytes:02x?}"
    );
}

#[test]
fn the_brief_attributes_each_match_only_its_own_pushers() {
    assert!(
        Command::new("wasm-tools")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success()),
        "wasm-tools is required by this test and is not runnable"
    );
    let dir = scratch("brief-refs");
    let wat = dir.join("sample.wat");
    let wasm_path = dir.join("sample.wasm");
    std::fs::write(
        &wat,
        r#"(module
            (memory (export "memory") 1)
            (data (i32.const 100) "shared needle here\00")
            (data (i32.const 300) "shared needle here\00")
            (func (export "a") (result i32) i32.const 100 i32.load8_u)
            (func (export "b") (result i32) i32.const 300 i32.load8_u))"#,
    )
    .expect("writing fixture");
    let assembled = Command::new("wasm-tools")
        .arg("parse")
        .arg(&wat)
        .arg("-o")
        .arg(&wasm_path)
        .output()
        .expect("running wasm-tools");
    assert!(assembled.status.success());

    let out = Command::new(env!("CARGO_BIN_EXE_unwasm"))
        .arg("investigate")
        .arg(&wasm_path)
        .arg("--string")
        .arg("shared needle here")
        .output()
        .expect("running unwasm");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let brief = String::from_utf8_lossy(&out.stdout).to_string();
    let line_for = |guest: &str| {
        brief
            .lines()
            .find(|line| line.contains(&format!("guest {guest}")))
            .unwrap_or_else(|| panic!("a line for guest {guest}:\n{brief}"))
            .to_string()
    };
    assert!(line_for("100").contains("referenced by f0"), "{brief}");
    assert!(!line_for("100").contains("f1"), "{brief}");
    assert!(line_for("300").contains("referenced by f1"), "{brief}");
    assert!(!line_for("300").contains("f0"), "{brief}");
}

#[test]
fn a_quote_in_the_destination_name_does_not_break_the_map() {
    let dir = scratch("quote-name");
    // Assemble the sample again under this test's own scratch name.
    let wat = dir.join("sample.wat");
    std::fs::write(&wat, SAMPLE).expect("writing fixture");
    let module = dir.join("sample.wasm");
    let assembled = Command::new("wasm-tools")
        .arg("parse")
        .arg(&wat)
        .arg("-o")
        .arg(&module)
        .output()
        .expect("running wasm-tools");
    assert!(assembled.status.success());

    for name in ["we\"ird.rs", "back\\slash.rs"] {
        let slice = dir.join(name);
        let out = Command::new(env!("CARGO_BIN_EXE_unwasm"))
            .arg("decompile")
            .arg(&module)
            .arg("--only")
            .arg("1")
            .arg("--bare")
            .arg("--offsets")
            .arg("-o")
            .arg(&slice)
            .output()
            .expect("running unwasm");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let map = std::fs::read_to_string(dir.join("offsets.json")).expect("map beside");
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        assert!(
            map.contains(&format!("\"file\": \"{escaped}\"")),
            "escaped name for {name}:\n{map}"
        );
        assert_eq!(map.matches('{').count(), map.matches('}').count(), "{map}");
    }
}

#[test]
fn a_string_quoting_a_stub_line_is_not_a_stub() {
    let dir = scratch("stub-text");
    let wat = dir.join("sample.wat");
    std::fs::write(
        &wat,
        r#"(module
            (memory (export "memory") 1)
            (data (i32.const 100) "function #1 was not decompiled\00")
            (func (export "a") (result i32) i32.const 100 i32.load8_u)
            (func (export "b") (result i32) i32.const 300 i32.load8_u))"#,
    )
    .expect("writing fixture");
    let module = dir.join("sample.wasm");
    let assembled = Command::new("wasm-tools")
        .arg("parse")
        .arg(&wat)
        .arg("-o")
        .arg(&module)
        .output()
        .expect("running wasm-tools");
    assert!(assembled.status.success());

    let slice = dir.join("slice.rs");
    let out = Command::new(env!("CARGO_BIN_EXE_unwasm"))
        .arg("decompile")
        .arg(&module)
        .arg("--only")
        .arg("0")
        .arg("-o")
        .arg(&slice)
        .output()
        .expect("running unwasm");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let summary = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        summary.contains("1 bodies and 1 stubs of 2 functions"),
        "the quoted stub line in the data is not a stub: {summary}"
    );
}
