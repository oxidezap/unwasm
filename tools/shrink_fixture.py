#!/usr/bin/env python3
"""Opt-in recipe for shrinking a wasm fixture with wasm-tools shrink.

This is maintenance tooling, not a unwasm command and not a runtime
dependency. It uses only the Python standard library plus the external
tools the harness already needs, wasm-tools, node and a built unwasm.

The predicate has two modes. Static mode checks that the module is valid
and that unwasm investigate still resolves one string at at least two
distinct guest addresses, each referenced from at least two distinct
functions in total. Static mode makes no claim that execution is preserved.

Linked mode adds an execution anchor for import-free synthetic modules.
The referencing functions must be the configured exports. Node runs both
exports, then writes a different byte at each referenced guest address
and requires both returns to change to configured values. A module whose
exports return constants, or whose string references sit in dead
functions, fails linked mode even when the baseline returns match.

Exit codes. For the predicate, 0 means the property holds, 1 means every
check ran and the property is gone, and 2 means a check could not run or
failed to run cleanly, including an invalid module, a signalled tool, a
spawn failure or a timeout. For the shrink driver, 0 means shrink
finished and the candidate passes the predicate, 1 means shrink finished
but the candidate does not pass, and 2 covers the predicate code 2 cases
plus shrink timeout and shrink failure. A timeout is never a success.

Summaries contain sizes, hashes, counts and timings only. They contain
no guest addresses, no file offsets and no needle text.
"""

import argparse
import hashlib
import json
import os
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SCHEMA = "unwasm-investigation/1"
CONFIG_ENV = "SHRINK_FIXTURE_CONFIG"

NODE_DRIVER = r"""
const fs = require('fs');
const file = process.argv[1];
const cfg = JSON.parse(process.argv[2]);
try {
  const instance = new WebAssembly.Instance(
    new WebAssembly.Module(fs.readFileSync(file)), {});
  const a = instance.exports[cfg.export_a];
  const b = instance.exports[cfg.export_b];
  if (typeof a !== 'function' || typeof b !== 'function') process.exit(1);
  if (a() !== cfg.expect_a || b() !== cfg.expect_b) process.exit(1);
  if (!instance.exports.memory) process.exit(1);
  const mem = new Uint8Array(instance.exports.memory.buffer);
  mem[cfg.guest_a] = cfg.mutated_byte;
  mem[cfg.guest_b] = cfg.mutated_byte;
  if (a() !== cfg.expect_a_after || b() !== cfg.expect_b_after) process.exit(1);
  process.exit(0);
} catch (error) {
  if (error instanceof WebAssembly.RuntimeError
      || error instanceof WebAssembly.CompileError
      || error instanceof WebAssembly.LinkError
      || error instanceof RangeError) {
    process.exit(1);
  }
  process.exit(2);
}
"""


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def run_timed(args, timeout, env=None):
    """Return (elapsed_seconds, CompletedProcess or None on timeout).

    A spawn failure is a check failure, reported like a timeout.
    """
    started = time.monotonic()
    try:
        done = subprocess.run(
            args, env=env, timeout=timeout,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    except (OSError, subprocess.TimeoutExpired):
        return time.monotonic() - started, None
    return time.monotonic() - started, done


def timed_stats(times):
    if not times:
        return None
    return {
        "n": len(times),
        "median_seconds": round(statistics.median(times), 4),
        "min_seconds": round(min(times), 4),
        "max_seconds": round(max(times), 4),
    }


def investigate(path, cfg):
    """Run unwasm investigate and return the report, or None on failure."""
    _, done = run_timed(
        [cfg["unwasm"], "investigate", path, "--string", cfg["needle"],
         "--json"], cfg["check_timeout"])
    if done is None or done.returncode != 0:
        return None
    try:
        report = json.loads(done.stdout.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    if report.get("schema") != SCHEMA:
        return None
    return report


def static_facts(report):
    """Counts behind the static property. No offsets leave this function."""
    try:
        anchor = report["strings"][0]
        matches = anchor["matches"]
        refs = anchor["references"]
    except (KeyError, IndexError, TypeError):
        return None
    placed = [m["guest_address"] for m in matches
              if m.get("guest_address") is not None]
    referenced = {r["address"] for r in refs}
    guests_with_refs = {g for g in placed if g in referenced}
    return {
        "matches": len(matches),
        "placed_distinct_guests": len(set(placed)),
        "guests_with_refs": len(guests_with_refs),
        "distinct_ref_funcs": len({r["func"] for r in refs}),
        "refs": refs,
        "exports_by_func": {
            f["index"]: f.get("exports") or [] for f in report["functions"]},
    }


def static_holds(facts, cfg=None):
    cfg = cfg or {}
    min_guests = cfg.get("min_guests", 2)
    min_ref_funcs = cfg.get("min_ref_funcs", 2)
    return (facts["placed_distinct_guests"] >= min_guests
            and facts["guests_with_refs"] >= min_guests
            and facts["distinct_ref_funcs"] >= min_ref_funcs)


def predicate(path, cfg):
    _, done = run_timed([cfg["wasm_tools"], "validate", path],
                        cfg["check_timeout"])
    if done is None or done.returncode != 0:
        return 2
    report = investigate(path, cfg)
    if report is None:
        return 2
    facts = static_facts(report)
    if facts is None:
        return 2
    if not static_holds(facts, cfg):
        return 1
    if cfg["mode"] == "static":
        return 0
    exports = facts["exports_by_func"]
    guests = {}
    for wanted in (cfg["export_a"], cfg["export_b"]):
        found = {r["address"] for r in facts["refs"]
                 if wanted in exports.get(r["func"], [])}
        if len(found) != 1:
            return 1
        guests[wanted] = found.pop()
    if guests[cfg["export_a"]] == guests[cfg["export_b"]]:
        return 1
    node_cfg = {
        "export_a": cfg["export_a"], "export_b": cfg["export_b"],
        "expect_a": cfg["expect_a"], "expect_b": cfg["expect_b"],
        "mutated_byte": cfg["mutated_byte"],
        "expect_a_after": cfg["expect_a_after"],
        "expect_b_after": cfg["expect_b_after"],
        "guest_a": guests[cfg["export_a"]],
        "guest_b": guests[cfg["export_b"]],
    }
    _, done = run_timed(
        ["node", "-e", NODE_DRIVER, path, json.dumps(node_cfg)],
        cfg["check_timeout"])
    if done is None:
        return 2
    if done.returncode == 0:
        return 0
    if done.returncode == 1:
        return 1
    return 2


def config_from_env():
    try:
        return json.loads(os.environ[CONFIG_ENV])
    except (KeyError, json.JSONDecodeError):
        return None


def predicate_command(cfg, tmpdir):
    """Write the executable predicate script wasm-tools will invoke."""
    script = Path(__file__).resolve()
    wrapper = Path(tmpdir) / "predicate"
    wrapper.write_text(
        "#!/bin/sh\nexec {} {} _predicate \"$@\"\n".format(
            shlex.quote(shutil.which("python3") or sys.executable),
            shlex.quote(str(script))))
    wrapper.chmod(0o755)
    env = dict(os.environ)
    env[CONFIG_ENV] = json.dumps(cfg)
    return [str(wrapper)], env


def run_predicate(cfg, env, target):
    elapsed, done = run_timed(
        [sys.executable, str(Path(__file__).resolve()), "_predicate",
         str(target)], cfg["check_timeout"] + 5, env=env)
    if done is None or done.returncode < 0:
        return 2, elapsed
    return done.returncode, elapsed


def check_reps(cfg, env, target, reps):
    times = []
    code = 2
    for _ in range(reps):
        code, elapsed = run_predicate(cfg, env, target)
        times.append(elapsed)
        if code != 0:
            break
    return code, times


def shrink_summary(cfg, args):
    source = Path(args.input)
    original = source.read_bytes()
    summary = {
        "mode": cfg["mode"],
        "input_name": source.name,
        "input_bytes": len(original),
        "input_sha256": sha256(original),
        "attempts": args.attempts,
        "seed": args.seed,
        "min_guests": cfg.get("min_guests", 2),
        "min_ref_funcs": cfg.get("min_ref_funcs", 2),
        "wasm_tools": _tool_version(cfg["wasm_tools"]),
        "outcome": "not-run",
    }
    with tempfile.TemporaryDirectory() as tmp:
        predicate_cmd, env = predicate_command(cfg, tmp)
        code, times = check_reps(cfg, env, source, args.check_reps)
        summary["check_before"] = timed_stats(times)
        if code != 0:
            summary["outcome"] = "precheck-failed"
            summary["precheck_exit"] = code
            return summary, (1 if code == 1 else 2)
        output = Path(args.output)
        started = time.monotonic()
        try:
            done = subprocess.run(
                [cfg["wasm_tools"], "shrink", predicate_cmd[0], str(source),
                 "-o", str(output), "--attempts", str(args.attempts),
                 "--seed", str(args.seed)],
                env=env, timeout=args.shrink_timeout,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            shrink_code = done.returncode
        except subprocess.TimeoutExpired:
            shrink_code = None
        summary["shrink_seconds"] = round(time.monotonic() - started, 4)
        preserved = source.read_bytes()
        summary["input_preserved"] = preserved == original
        if shrink_code is None:
            summary["outcome"] = "shrink-timeout"
            return summary, 2
        if shrink_code != 0:
            summary["outcome"] = "shrink-failed"
            return summary, 2
        if not output.exists():
            summary["outcome"] = "shrink-failed"
            return summary, 2
        candidate = output.read_bytes()
        summary["output_bytes"] = len(candidate)
        summary["output_sha256"] = sha256(candidate)
        code, times = check_reps(cfg, env, output, args.check_reps)
        summary["check_after"] = timed_stats(times)
        facts = _facts_for(cfg, output) if code == 0 else None
        if facts:
            summary["candidate_facts"] = facts
        if code == 0:
            summary["outcome"] = "preserved"
            return summary, 0
        if code == 1:
            summary["outcome"] = "candidate-not-preserved"
            return summary, 1
        summary["outcome"] = "candidate-check-failed"
        return summary, 2


def _facts_for(cfg, target):
    report = investigate(str(target), cfg)
    if report is None:
        return None
    facts = static_facts(report)
    if facts is None:
        return None
    return {k: facts[k] for k in
            ("matches", "placed_distinct_guests", "guests_with_refs",
             "distinct_ref_funcs")}


def _tool_version(tool):
    _, done = run_timed([tool, "--version"], 10)
    if done is None or done.returncode != 0:
        return None
    return done.stdout.decode("utf-8", "replace").strip().splitlines()[0]


def _uleb(data, pos):
    result = 0
    shift = 0
    while pos < len(data):
        byte = data[pos]
        pos += 1
        result |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return result, pos
        shift += 7
    raise ValueError("truncated LEB128")


def _skip_offset_expr(data, pos):
    opcode = data[pos]
    pos += 1
    if opcode in (0x41, 0x23):
        _, pos = _uleb(data, pos)
    if data[pos] != 0x0B:
        raise ValueError("unsupported offset expression")
    return pos + 1


def segment_payloads(data):
    """Data segment payloads, for candidate strings only.

    Placement is unwasm's job, not this parser's. Candidates found here
    are confirmed or refused by investigate before anything uses them.
    """
    if data[:4] != b"\0asm":
        return []
    payloads = []
    pos = 8
    try:
        while pos < len(data):
            section = data[pos]
            pos += 1
            size, pos = _uleb(data, pos)
            end = pos + size
            if section == 11:
                count, pos = _uleb(data, pos)
                for _ in range(count):
                    kind, pos = _uleb(data, pos)
                    if kind == 1:
                        pass
                    elif kind == 0:
                        pos = _skip_offset_expr(data, pos)
                    elif kind == 2:
                        _, pos = _uleb(data, pos)
                        pos = _skip_offset_expr(data, pos)
                    else:
                        raise ValueError("unknown segment kind")
                    seg_len, pos = _uleb(data, pos)
                    payloads.append(data[pos:pos + seg_len])
                    pos += seg_len
            pos = end
    except (ValueError, IndexError):
        return payloads
    return payloads


def discover(args, cfg_base):
    data = Path(args.input).read_bytes()
    candidates = {}
    for index, payload in enumerate(segment_payloads(data)):
        for match in re.finditer(rb"[ -~]{%d,}" % args.min_length, payload):
            text = match.group().decode("ascii")
            entry = candidates.setdefault(text, {"segments": set(),
                                                  "first": index})
            entry["segments"].add(index)
            entry["first"] = min(entry["first"], index)
    ordered = sorted(
        candidates.items(),
        key=lambda item: (-len(item[1]["segments"]), item[1]["first"],
                          item[0]))
    started = time.monotonic()
    tried = 0
    best = None
    for text, _entry in ordered:
        if tried >= args.max_candidates:
            break
        if time.monotonic() - started > args.time_budget:
            break
        tried += 1
        cfg = dict(cfg_base, needle=text)
        report = investigate(args.input, cfg)
        if report is None:
            continue
        facts = static_facts(report)
        if facts is None:
            continue
        kept = {k: facts[k] for k in
                ("matches", "placed_distinct_guests", "guests_with_refs",
                 "distinct_ref_funcs")}
        score = (kept["guests_with_refs"], kept["distinct_ref_funcs"])
        if best is None or score > best[0]:
            best = (score, {"facts": kept,
                            "needle_sha256": sha256(text.encode("utf-8"))})
        if static_holds(facts, cfg_base):
            Path(args.out).write_text(text, encoding="utf-8")
            return {
                "selected": True, "tried": tried,
                "needle_sha256": sha256(text.encode("utf-8")),
                "facts": kept,
            }, 0
    summary = {"selected": False, "tried": tried,
               "candidates": len(ordered)}
    if best is not None:
        summary["best"] = best[1]
    return summary, 1


SYNTHETIC_NEEDLE = "shared needle here"


def synthetic_wat(second_string=SYNTHETIC_NEEDLE, first_body=None,
                  second_body=None, dead_refs=False):
    if first_body is None:
        first_body = "i32.const 100 i32.load8_u"
    if second_body is None:
        second_body = "i32.const 300 i32.load8_u i32.const 1 i32.add"
    parts = [
        "(module (memory (export \"memory\") 1)",
        f'  (data (i32.const 100) "{SYNTHETIC_NEEDLE}\\00")',
        f'  (data (i32.const 300) "{second_string}\\00")',
        f'  (data (i32.const 1000) "{"unrelated-data-" * 2048}")',
        f'  (func (export "first") (result i32) {first_body})',
        f'  (func (export "second") (result i32) {second_body})',
    ]
    if dead_refs:
        parts.append("  (func (result i32) i32.const 100 i32.load8_u)")
        parts.append("  (func (result i32) i32.const 300 i32.load8_u)")
    for i in range(30):
        start = 1000 + i * 7919
        body = f"i32.const {start}" + "".join(
            f" i32.const {start + k * 104729} i32.add" for k in range(40))
        if i % 3 == 0:
            body += " i32.const 1000 i32.load8_u i32.add"
        parts.append(f"  (func (result i32) {body})")
    parts.append(")")
    return "\n".join(parts)


def assemble(wasm_tools, path, wat):
    wat_path = path.with_suffix(".wat")
    wat_path.write_text(wat)
    _, done = run_timed([wasm_tools, "parse", str(wat_path), "-o", str(path)], 30)
    if done is None or done.returncode != 0:
        detail = "" if done is None else done.stderr.decode("utf-8", "replace")
        raise RuntimeError(f"wasm-tools parse failed for {path}: {detail}")


def node_returns(path):
    driver = (
        "const fs=require('fs');"
        "const i=new WebAssembly.Instance("
        "new WebAssembly.Module(fs.readFileSync(process.argv[1])),{});"
        "console.log(JSON.stringify([i.exports.first(),i.exports.second()]));")
    _, done = run_timed(["node", "-e", driver, str(path)], 10)
    if done is None or done.returncode != 0:
        return None
    try:
        return json.loads(done.stdout.decode("utf-8"))
    except json.JSONDecodeError:
        return None


def self_check(args, cfg_base):
    cfg = dict(cfg_base, mode="linked", needle=SYNTHETIC_NEEDLE,
               min_guests=2, min_ref_funcs=2,
               export_a="first", export_b="second", expect_a=115,
               expect_b=116, mutated_byte=76, expect_a_after=76,
               expect_b_after=77)
    env = dict(os.environ)
    env[CONFIG_ENV] = json.dumps(cfg)
    cases = {}
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)

        def build(name, **kwargs):
            path = tmp / f"{name}.wasm"
            assemble(cfg["wasm_tools"], path, synthetic_wat(**kwargs))
            return path

        def classify(name, path):
            code, _ = run_predicate(cfg, env, path)
            cases[name] = {"predicate_exit": code,
                           "node_returns": node_returns(path)}
            return code

        original = build("original")
        single = build("single", second_string="shared other text")
        wrong = build("wrong", first_body="i32.const 100 i32.load8_u i32.const 1 i32.add")
        hardcoded = build(
            "hardcoded",
            first_body="i32.const 115", second_body="i32.const 116",
            dead_refs=True)
        constant_returns = build(
            "constant-returns",
            first_body="i32.const 100 drop i32.const 115",
            second_body="i32.const 300 drop i32.const 116")
        invalid = tmp / "invalid.wasm"
        invalid.write_bytes(b"not wasm")
        expected = {"original": 0, "single": 1, "wrong": 1,
                    "hardcoded": 1, "constant-returns": 1, "invalid": 2}
        classify("original", original)
        classify("single", single)
        classify("wrong", wrong)
        classify("hardcoded", hardcoded)
        classify("constant-returns", constant_returns)
        classify("invalid", invalid)
        checks_ok = all(cases[name]["predicate_exit"] == code
                        for name, code in expected.items())
        # The single-copy control still returns the anchored values, so
        # its exit 1 isolates the missing static property. The hardcoded
        # control passes the static property through two dead functions
        # and also returns the anchored values, so its exit 1 comes from
        # the linked check refusing references outside the exports. The
        # constant-returns control keeps the references in the exports
        # and returns constants, so its exit 1 comes from the memory
        # mutation step of the linked check.
        isolation_ok = (cases["single"]["node_returns"] == [115, 116]
                        and cases["hardcoded"]["node_returns"] == [115, 116]
                        and cases["constant-returns"]["node_returns"]
                        == [115, 116])
        output = tmp / "shrunk.wasm"
        shrink_args = argparse.Namespace(
            input=str(original), output=str(output),
            attempts=args.attempts, seed=args.seed,
            check_reps=args.check_reps, shrink_timeout=args.shrink_timeout)
        summary, code = shrink_summary(cfg, shrink_args)
        return {
            "controls": cases, "controls_ok": checks_ok,
            "isolation_ok": isolation_ok, "shrink": summary,
        }, (0 if checks_ok and isolation_ok and code == 0 else 1)


def add_common(parser):
    parser.add_argument("--wasm-tools",
                        default=os.environ.get("WASM_TOOLS", "wasm-tools"))
    parser.add_argument("--unwasm",
                        default=os.environ.get("UNWASM", "target/debug/unwasm"))
    parser.add_argument("--check-timeout", type=float, default=10)


def base_cfg(args):
    return {"wasm_tools": args.wasm_tools, "unwasm": args.unwasm,
            "check_timeout": args.check_timeout}


def emit(summary, summary_path=None):
    text = json.dumps(summary, indent=2, sort_keys=True)
    print(text)
    if summary_path:
        Path(summary_path).write_text(text + "\n")


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Shrink a wasm fixture while a predicate holds. "
                    "See the module docstring for modes and exit codes.")
    sub = parser.add_subparsers(dest="command", required=True)

    shrink = sub.add_parser("shrink", help="shrink INPUT to the output path")
    shrink.add_argument("input")
    shrink.add_argument("-o", "--output", required=True)
    group = shrink.add_mutually_exclusive_group(required=True)
    group.add_argument("--needle")
    group.add_argument("--needle-file")
    shrink.add_argument("--mode", choices=["static", "linked"],
                        default="static")
    shrink.add_argument("--export-a", default="first")
    shrink.add_argument("--export-b", default="second")
    shrink.add_argument("--expect-a", type=int, default=115)
    shrink.add_argument("--expect-b", type=int, default=116)
    shrink.add_argument("--mutated-byte", type=int, default=76)
    shrink.add_argument("--expect-a-after", type=int, default=76)
    shrink.add_argument("--expect-b-after", type=int, default=77)
    shrink.add_argument("--min-guests", type=int, default=2)
    shrink.add_argument("--min-ref-funcs", type=int, default=2)
    shrink.add_argument("--attempts", type=int, default=100)
    shrink.add_argument("--seed", type=int, default=42)
    shrink.add_argument("--shrink-timeout", type=float, default=600)
    shrink.add_argument("--check-reps", type=int, default=5)
    shrink.add_argument("--summary")
    add_common(shrink)

    find = sub.add_parser(
        "discover",
        help="write the first needle whose investigate report already "
             "holds the static property")
    find.add_argument("input")
    find.add_argument("--out", required=True)
    find.add_argument("--min-length", type=int, default=12)
    find.add_argument("--min-guests", type=int, default=2)
    find.add_argument("--min-ref-funcs", type=int, default=2)
    find.add_argument("--max-candidates", type=int, default=200)
    find.add_argument("--time-budget", type=float, default=240)
    find.add_argument("--summary")
    add_common(find)

    check = sub.add_parser(
        "self-check",
        help="classify synthetic controls and shrink the linked fixture")
    check.add_argument("--attempts", type=int, default=100)
    check.add_argument("--seed", type=int, default=42)
    check.add_argument("--shrink-timeout", type=float, default=600)
    check.add_argument("--check-reps", type=int, default=5)
    check.add_argument("--summary")
    add_common(check)

    pred = sub.add_parser("_predicate", help=argparse.SUPPRESS)
    pred.add_argument("path")

    args = parser.parse_args(argv)
    if args.command == "_predicate":
        cfg = config_from_env()
        return 2 if cfg is None else predicate(args.path, cfg)
    cfg = base_cfg(args)
    if args.command == "shrink":
        needle = args.needle
        if args.needle_file:
            needle = Path(args.needle_file).read_text(
                encoding="utf-8").rstrip("\n")
        cfg.update({
            "needle": needle, "mode": args.mode,
            "min_guests": args.min_guests,
            "min_ref_funcs": args.min_ref_funcs,
            "export_a": args.export_a, "export_b": args.export_b,
            "expect_a": args.expect_a, "expect_b": args.expect_b,
            "mutated_byte": args.mutated_byte,
            "expect_a_after": args.expect_a_after,
            "expect_b_after": args.expect_b_after,
        })
        summary, code = shrink_summary(cfg, args)
        emit(summary, args.summary)
        return code
    if args.command == "discover":
        cfg.update({"mode": "static", "needle": "",
                    "min_guests": args.min_guests,
                    "min_ref_funcs": args.min_ref_funcs})
        summary, code = discover(args, cfg)
        emit(summary, args.summary)
        return code
    summary, code = self_check(args, cfg)
    emit(summary, args.summary)
    return code


if __name__ == "__main__":
    sys.exit(main())
