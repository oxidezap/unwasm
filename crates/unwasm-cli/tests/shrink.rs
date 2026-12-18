//! A pilot for shrinking an analysis fixture with `wasm-tools shrink`.
//!
//! The fixture is synthetic and benign. Two functions push the guest
//! addresses of two copies of one string, and 30 unrelated functions with a
//! large unrelated data segment sit beside them. The property under test is
//! the stable one `unwasm investigate` already reports. Exactly two matches
//! for the string, at distinct guest addresses, each pushed by a distinct
//! function. The same predicate also runs the two exported functions in
//! node and requires 115 and 116, so a candidate that keeps the pushes but
//! drops a load is rejected.
//!
//! The predicate is a small Rust program this test compiles into its
//! scratch directory. It uses the exit codes the shrink contract needs and
//! one more distinction of its own. Zero means the property holds. One
//! means the module is valid and every check ran, but the property or the
//! execution anchor is gone. Two means a check itself failed, which covers
//! an invalid module, a nonzero or signalled tool exit, a spawn failure and
//! a timeout. `wasm-tools shrink` treats every nonzero code as
//! uninteresting. This test treats only zero as success, and a shrink
//! timeout or nonzero exit fails the test rather than counting as a result.
//!
//! Nothing here adds a command to unwasm or a runtime dependency. The
//! tools are the ones the harness already needs, and the comparison this
//! test makes is between the original fixture and the shrunk candidate it
//! produced. Offsets and function indices in the candidate belong to the
//! candidate. They say nothing about any other module.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::Digest as _;

const NEEDLE: &str = "shared needle here";
const ATTEMPTS: u32 = 100;
const SEED: u32 = 42;
const SHRINK_LIMIT: Duration = Duration::from_secs(180);

/// The predicate program, compiled by this test with rustc.
///
/// It runs `wasm-tools validate`, then `unwasm investigate --json` with the
/// binary named by `PILOT_UNWASM`, then the two exports in node. Parsing is
/// limited to the schema this crate writes, and a shape it cannot read is a
/// check failure (2) rather than a missing property (1).
const PREDICATE_RS: &str = r##"
use std::io::Read as _;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const NEEDLE: &str = "shared needle here";
const LIMIT: Duration = Duration::from_secs(10);

const NODE_DRIVER: &str = r#"
const fs = require('fs');
try {
  const bytes = fs.readFileSync(process.argv[1]);
  const instance = new WebAssembly.Instance(new WebAssembly.Module(bytes), {});
  if (typeof instance.exports.first !== 'function'
      || typeof instance.exports.second !== 'function') {
    process.exit(1);
  }
  const first = instance.exports.first();
  const second = instance.exports.second();
  process.exit(first === 115 && second === 116 ? 0 : 1);
} catch (error) {
  if (error instanceof WebAssembly.RuntimeError
      || error instanceof WebAssembly.CompileError
      || error instanceof WebAssembly.LinkError) {
    process.exit(1);
  }
  process.exit(2);
}
"#;

fn run_limited(command: &mut Command) -> Option<(ExitStatus, Vec<u8>)> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let mut stdout_pipe = child.stdout.take()?;
    let mut stderr_pipe = child.stderr.take()?;
    let (status, stdout) = std::thread::scope(|scope| {
        let out_reader = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });
        let err_reader = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if started.elapsed() <= LIMIT => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = child.kill();
                    break None;
                }
            }
        };
        let stdout = out_reader.join().unwrap_or_default();
        let _ = err_reader.join();
        (status, stdout)
    });
    status.map(|status| (status, stdout))
}

fn number_at(text: &str, at: usize) -> Option<(Option<i64>, usize)> {
    let rest = &text[at..];
    if let Some(stripped) = rest.strip_prefix("null") {
        return Some((None, text.len() - stripped.len()));
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let value: i64 = rest[..end].parse().ok()?;
    Some((Some(value), at + end))
}

fn parse_report(stdout: &[u8]) -> Option<(Vec<Option<i64>>, Vec<(i64, i64)>)> {
    let text = std::str::from_utf8(stdout).ok()?;
    if !text.contains("\"schema\": \"unwasm-investigation/1\"") {
        return None;
    }
    let matches_at = text.find("\"matches\": [")?;
    let refs_at = text[matches_at..].find("\"references\": [")? + matches_at;
    let matches_text = &text[matches_at..refs_at];
    let mut guests = Vec::new();
    let mut at = 0;
    while let Some(found) = matches_text[at..].find("\"guest_address\": ") {
        let (value, next) = number_at(matches_text, at + found + "\"guest_address\": ".len())?;
        guests.push(value);
        at = next;
    }
    let refs_text = &text[refs_at..];
    let refs_end = refs_text.find(']')?;
    let refs_text = &refs_text[..refs_end];
    let mut refs = Vec::new();
    let mut at = 0;
    while let Some(found) = refs_text[at..].find("\"address\": ") {
        let start = at + found + "\"address\": ".len();
        let (address, next) = number_at(refs_text, start)?;
        let address = address?;
        let func_at = next + refs_text[next..].find("\"func\": ")?;
        let (func, next) = number_at(refs_text, func_at + "\"func\": ".len())?;
        refs.push((address, func?));
        at = next;
    }
    Some((guests, refs))
}

fn property_holds(guests: &[Option<i64>], refs: &[(i64, i64)]) -> bool {
    if guests.len() != 2 || refs.len() != 2 {
        return false;
    }
    let (Some(first_guest), Some(second_guest)) = (guests[0], guests[1]) else {
        return false;
    };
    if first_guest == second_guest {
        return false;
    }
    let mut addresses: Vec<i64> = refs.iter().map(|reference| reference.0).collect();
    let mut funcs: Vec<i64> = refs.iter().map(|reference| reference.1).collect();
    addresses.sort_unstable();
    funcs.sort_unstable();
    addresses.dedup();
    funcs.dedup();
    addresses.len() == 2
        && funcs.len() == 2
        && addresses.contains(&first_guest)
        && addresses.contains(&second_guest)
}

fn check(path: &str) -> i32 {
    let Some((status, _)) = run_limited(Command::new("wasm-tools").arg("validate").arg(path))
    else {
        return 2;
    };
    if status.code() != Some(0) {
        return 2;
    }
    let Ok(unwasm) = std::env::var("PILOT_UNWASM") else {
        return 2;
    };
    let Some((status, stdout)) = run_limited(
        Command::new(&unwasm)
            .arg("investigate")
            .arg(path)
            .arg("--string")
            .arg(NEEDLE)
            .arg("--json"),
    ) else {
        return 2;
    };
    if status.code() != Some(0) {
        return 2;
    }
    let Some((guests, refs)) = parse_report(&stdout) else {
        return 2;
    };
    if !property_holds(&guests, &refs) {
        return 1;
    }
    let Some((status, _)) =
        run_limited(Command::new("node").arg("-e").arg(NODE_DRIVER).arg(path))
    else {
        return 2;
    };
    match status.code() {
        Some(0) => 0,
        Some(1) => 1,
        _ => 2,
    }
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or_default();
    std::process::exit(check(&path));
}
"##;

fn scratch(name: &str) -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("../../target/unwasm-cli-tests");
    path.push(name);
    path.push(format!("p{}", std::process::id()));
    std::fs::create_dir_all(&path).expect("creating scratch");
    path
}

fn require_tool(name: &str) {
    assert!(
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success()),
        "{name} is required by this test and is not runnable"
    );
}

fn sha256(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The synthetic fixture. `second_string` is what makes the control a
/// control. It points the second function at a different string, so the
/// needle occurs once and the property is gone while the module stays
/// valid and both functions still execute.
fn fixture(second_string: &str) -> String {
    let mut wat = format!(
        r#"(module
    (memory (export "memory") 1)
    (data (i32.const 100) "{NEEDLE}\00")
    (data (i32.const 300) "{second_string}\00")
    (func (export "second") (result i32)
        i32.const 300 i32.load8_u i32.const 1 i32.add)
    (data (i32.const 1000) "{}")
    (func (export "first") (result i32)
        i32.const 100 i32.load8_u)
"#,
        "unrelated-data-".repeat(2048)
    );
    for i in 0..30i32 {
        let start = 1000 + i * 7919;
        let mut body = format!("i32.const {start}");
        for step in 0..40i32 {
            body.push_str(&format!(" i32.const {} i32.add", start + step * 104729));
        }
        if i % 3 == 0 {
            body.push_str(" i32.const 1000 i32.load8_u i32.add");
        }
        wat.push_str(&format!("    (func (result i32) {body})\n"));
    }
    wat.push_str(")\n");
    wat
}

fn assemble(dir: &Path, stem: &str, wat: &str) -> PathBuf {
    let source = dir.join(format!("{stem}.wat"));
    let wasm_path = dir.join(format!("{stem}.wasm"));
    std::fs::write(&source, wat).expect("writing fixture");
    let assembled = Command::new("wasm-tools")
        .arg("parse")
        .arg(&source)
        .arg("-o")
        .arg(&wasm_path)
        .output()
        .expect("running wasm-tools");
    assert!(
        assembled.status.success(),
        "wasm-tools rejected the fixture:\n{}",
        String::from_utf8_lossy(&assembled.stderr)
    );
    wasm_path
}

fn compile_predicate(dir: &Path) -> PathBuf {
    let source = dir.join("predicate.rs");
    let binary = dir.join("predicate");
    std::fs::write(&source, PREDICATE_RS).expect("writing the predicate");
    let compiled = Command::new("rustc")
        .arg("--edition")
        .arg("2024")
        .arg("-O")
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .output()
        .expect("running rustc");
    assert!(
        compiled.status.success(),
        "rustc rejected the predicate:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    binary
}

fn predicate_exit(predicate: &Path, target: &Path) -> i32 {
    let output = Command::new(predicate)
        .arg(target)
        .env("PILOT_UNWASM", env!("CARGO_BIN_EXE_unwasm"))
        .output()
        .expect("running the predicate");
    output
        .status
        .code()
        .unwrap_or_else(|| panic!("the predicate ended by signal on {target:?}"))
}

fn run_shrink(predicate: &Path, input: &Path, output: &Path, dir: &Path) -> Duration {
    let log = std::fs::File::create(dir.join("shrink.log")).expect("creating the shrink log");
    let err = std::fs::File::create(dir.join("shrink.err")).expect("creating the shrink log");
    let mut child = Command::new("wasm-tools")
        .arg("shrink")
        .arg(predicate)
        .arg(input)
        .arg("-o")
        .arg(output)
        .arg("--attempts")
        .arg(ATTEMPTS.to_string())
        .arg("--seed")
        .arg(SEED.to_string())
        .env("PILOT_UNWASM", env!("CARGO_BIN_EXE_unwasm"))
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err))
        .spawn()
        .expect("running wasm-tools shrink");
    let started = Instant::now();
    let status = loop {
        match child.try_wait().expect("waiting on wasm-tools shrink") {
            Some(status) => break status,
            None if started.elapsed() <= SHRINK_LIMIT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            None => {
                let _ = child.kill();
                panic!("wasm-tools shrink exceeded {SHRINK_LIMIT:?} and was killed");
            }
        }
    };
    assert!(
        status.success(),
        "wasm-tools shrink failed with {status}:\n{}",
        std::fs::read_to_string(dir.join("shrink.err")).unwrap_or_default()
    );
    started.elapsed()
}

#[test]
fn shrink_keeps_two_string_sites_and_their_execution() {
    require_tool("wasm-tools");
    require_tool("node");
    require_tool("rustc");

    let dir = scratch("wasm-tools-shrink-pilot");
    let predicate = compile_predicate(&dir);
    let original_path = assemble(&dir, "original", &fixture(NEEDLE));
    let control_path = assemble(&dir, "control", &fixture("other needle here"));
    // Both string sites stay, pushed by their own functions. `first`
    // returns 116 instead of 115, so only the execution check can refuse
    // this module. Without it the test would pass on the static property
    // alone, which is the candidate the static-only variant produced.
    let wrong_results_path = assemble(
        &dir,
        "wrong-results",
        r#"(module
            (memory (export "memory") 1)
            (data (i32.const 100) "shared needle here\00")
            (data (i32.const 300) "shared needle here\00")
            (func (export "first") (result i32)
                i32.const 100 i32.load8_u i32.const 1 i32.add)
            (func (export "second") (result i32)
                i32.const 300 i32.load8_u i32.const 1 i32.add))"#,
    );
    let invalid_path = dir.join("invalid.wasm");
    std::fs::write(&invalid_path, b"not wasm").expect("writing the invalid module");

    let original = std::fs::read(&original_path).expect("reading the original");
    let checked_at = Instant::now();
    assert_eq!(
        predicate_exit(&predicate, &original_path),
        0,
        "the original holds"
    );
    let original_check = checked_at.elapsed();
    assert_eq!(
        predicate_exit(&predicate, &control_path),
        1,
        "a valid module without the property is property gone, not a check failure"
    );
    assert_eq!(
        predicate_exit(&predicate, &wrong_results_path),
        1,
        "both string sites with a wrong export result is property gone through execution"
    );
    assert_eq!(
        predicate_exit(&predicate, &invalid_path),
        2,
        "an invalid module is a check failure, not a missing property"
    );

    let shrunk_path = dir.join("shrunk.wasm");
    let shrink_elapsed = run_shrink(&predicate, &original_path, &shrunk_path, &dir);

    let preserved = std::fs::read(&original_path).expect("rereading the original");
    assert_eq!(preserved, original, "shrink left the input file untouched");

    let shrunk = std::fs::read(&shrunk_path).expect("reading the shrunk candidate");
    let checked_at = Instant::now();
    assert_eq!(
        predicate_exit(&predicate, &shrunk_path),
        0,
        "the shrunk candidate still holds the property and both executions"
    );
    let shrunk_check = checked_at.elapsed();
    let validated = Command::new("wasm-tools")
        .arg("validate")
        .arg(&shrunk_path)
        .output()
        .expect("validating the shrunk candidate");
    assert!(
        validated.status.success(),
        "the shrunk candidate is invalid:\n{}",
        String::from_utf8_lossy(&validated.stderr)
    );

    // The brief form says the same thing in the shape a reader sees. Two
    // string lines, two guest addresses, two different functions.
    let brief = Command::new(env!("CARGO_BIN_EXE_unwasm"))
        .arg("investigate")
        .arg(&shrunk_path)
        .arg("--string")
        .arg(NEEDLE)
        .output()
        .expect("running unwasm investigate");
    assert!(brief.status.success());
    let brief = String::from_utf8_lossy(&brief.stdout).to_string();
    let string_lines: Vec<&str> = brief
        .lines()
        .filter(|line| line.starts_with(&format!("string \"{NEEDLE}\":")))
        .collect();
    assert_eq!(string_lines.len(), 2, "{brief}");
    let guests: Vec<&str> = string_lines
        .iter()
        .map(|line| {
            line.split(" guest ")
                .nth(1)
                .expect("a guest address in the brief")
                .split([' ', ','])
                .next()
                .expect("a guest address in the brief")
        })
        .collect();
    let mut distinct_guests = guests.clone();
    distinct_guests.sort_unstable();
    distinct_guests.dedup();
    assert_eq!(distinct_guests.len(), 2, "{brief}");
    let refs: Vec<&str> = string_lines
        .iter()
        .map(|line| {
            line.split("referenced by ")
                .nth(1)
                .expect("a referencing function in the brief")
                .trim()
        })
        .collect();
    let mut distinct_refs = refs.clone();
    distinct_refs.sort_unstable();
    distinct_refs.dedup();
    assert_eq!(distinct_refs.len(), 2, "{brief}");

    assert!(
        shrunk.len() * 10 < original.len(),
        "the pilot fixture shrinks by more than ten to one: {} to {} bytes",
        original.len(),
        shrunk.len()
    );
    eprintln!(
        "shrink pilot: original {} bytes sha256 {}, shrunk {} bytes sha256 {}, \
         attempts {ATTEMPTS} seed {SEED}, shrink {:?}, predicate on original {:?}, \
         predicate on shrunk {:?}",
        original.len(),
        sha256(&original),
        shrunk.len(),
        sha256(&shrunk),
        shrink_elapsed,
        original_check,
        shrunk_check
    );
}
