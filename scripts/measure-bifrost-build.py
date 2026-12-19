#!/usr/bin/env python3
"""Measure Bifrost build-loop latency.

`mise run measure:bifrost:build -- <label> [--classes a,b] [--samples N]`

Every class runs one warm-up and N (default five) timed samples against the
warm target directory. An edit class injects a deterministic compiling
statement into an existing function body, times edit-to-command-completion,
then restores the original bytes and verifies their SHA-256. Evidence goes to
changes/active/bifrost-vortex-nextgen-olap/results/build-timings/<label>/.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import statistics
import subprocess
import sys
import time
import tomllib
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RESULTS = ROOT / "changes/active/bifrost-vortex-nextgen-olap/results/build-timings"
RELEASE_TARGET = ROOT / "target/profiling"  # `bench:build:release --target-dir`
SAMPLES = 5
MARKER = "// measure-bifrost-build"
SPLIT = ["bifrost-storage", "bifrost-ingest", "bifrost-forge", "bifrost-execution", "bifrost-oracle"]
COMPILING = re.compile(r"\b(?:Compiling|Checking) (\S+) v")
RELEASE_ENV = re.compile(r"^effective-env: (\w+)=(.*)$", re.M)
UNIT_FIELDS = ("start", "duration", "rmeta_time", "overlap_with_server_lib", "gap_after_server_lib")


@dataclass(frozen=True)
class Edit:
    """A function-body edit located by its unique signature line."""

    anchor: str
    root: str  # "bifrost" (every detected Bifrost package), one Bifrost package name, or "server"


@dataclass(frozen=True)
class Class:
    name: str
    edit: Edit | None
    test: str | None = None  # focused unit test name, resolved to its exact path
    command: str = "test"  # test | check | server | test_compile | release


ENGINE = Edit("fn siphash24_128(k0: u64, k1: u64, bytes: &[u8]) -> [u64; 2] {", "bifrost")
SCAN = Edit("fn derived_alloc_err(e: std::collections::TryReserveError) -> DataFusionError {", "bifrost-execution")
FUSED = Edit("fn push_arena_slice(arena: &mut Vec<u8>, bytes: &[u8]) -> DataFusionResult<u64> {", "bifrost")
# Private, non-`#[inline]`, non-generic: separates downstream invalidation from cross-crate inlining.
NON_INLINE = Edit("fn is_count_rep_layout(desc: &RecordDesc) -> bool {", "bifrost")

CLASSES = [
    Class("warm_noop_check", None, command="check"),
    Class("engine_private_edit", ENGINE, "sip128_matches_all_262_vectors"),
    Class("scan_private_edit", SCAN, "derived_dict_builds_once_and_reuses_across_workers"),
    Class("fused_private_edit", FUSED, "streaming_top_k_selects_top_counts_with_secondary_tie_order"),
    Class(
        "oracle_test_only_edit",
        Edit("fn oracle_peer_projection_digest_is_order_sensitive() {", "bifrost-oracle"),
        "oracle_peer_projection_digest_is_order_sensitive",
    ),
    Class("scribe_private_edit", Edit("fn row_partitions<'a>(", "bifrost"), "bucketing_is_exact_for_both_granularities"),
    Class(
        "forge_private_edit",
        Edit("fn after(now: DateTime<Utc>, duration: Duration) -> DateTime<Utc> {", "bifrost"),
        "due_rule_boundaries_match_risingwave",
    ),
    Class(
        "server_only_edit",
        Edit("fn visit_scope(bytes: &[u8], facts: &mut LogsWireFacts) -> Result<(), IngestError> {", "server"),
        command="server",
    ),
    Class("warm_test_compile", None, command="test_compile"),
    Class("release_bench_rebuild_engine", ENGINE, command="release"),
    Class("release_bench_rebuild_scan", SCAN, command="release"),
    Class("release_bench_rebuild_fused", FUSED, command="release"),
    Class("release_bench_rebuild_non_inline", NON_INLINE, command="release"),
]


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def run(cmd: list[str], *, check: bool = True, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    """Run `cmd` in its own process group; an interruption kills the whole group (cargo, rustc, linkers)."""
    child = subprocess.Popen(cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                             start_new_session=True, env={**os.environ, **(extra_env or {})})
    try:
        stdout, stderr = child.communicate()
    finally:
        if child.poll() is None:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait()
    proc = subprocess.CompletedProcess(cmd, child.returncode, stdout, stderr)
    if check and proc.returncode != 0:
        sys.stderr.write(proc.stdout[-4000:] + proc.stderr[-8000:])
        raise SystemExit(f"command failed ({proc.returncode}): {' '.join(cmd)}")
    return proc


def detect_packages() -> tuple[str, dict[str, Path]]:
    """Return the layout name and every present Bifrost package with its directory."""
    pkgs = {n: ROOT / "crates/vala" / n for n in SPLIT if (ROOT / "crates/vala" / n / "Cargo.toml").is_file()}
    if not pkgs:
        raise SystemExit("no Bifrost package found under crates/vala/")
    layout = "split" if len(pkgs) == len(SPLIT) else "partial"
    return layout, pkgs


class SourceEdit:
    """Owns one temporary source edit; restores exact bytes and verifies their hash."""

    active: list["SourceEdit"] = []

    def __init__(self, edit: Edit, pkgs: dict[str, Path]):
        if edit.root == "bifrost":
            roots = pkgs
        elif edit.root in pkgs:
            roots = {edit.root: pkgs[edit.root]}
        else:
            roots = {"wyrd-server": ROOT / "crates/wyrd/wyrd-server"}
        hits = [
            (pkg, path)
            for pkg, crate in roots.items()
            for path in (crate / "src").rglob("*.rs")
            if edit.anchor in path.read_text()
        ]
        if len(hits) != 1:
            raise SystemExit(f"anchor must occur in exactly one file, found {len(hits)}: {edit.anchor}")
        self.package, self.path = hits[0]
        self.original = self.path.read_bytes()
        self.sha = sha256(self.original)
        text = self.original.decode()
        if MARKER in text:
            raise SystemExit(f"{self.path} still contains an unrestored measurement edit; restore it first")
        lines = text.splitlines(keepends=True)
        idx = [i for i, line in enumerate(lines) if line.strip() == edit.anchor or line.rstrip().endswith(edit.anchor)]
        if len(idx) != 1:
            raise SystemExit(f"anchor must occur on exactly one line of {self.path}: {edit.anchor}")
        body = next(i for i in range(idx[0], len(lines)) if lines[i].rstrip().endswith("{"))
        self.insert_at = body + 1
        self.indent = re.match(r"\s*", lines[idx[0]]).group(0) + "    "
        self.lines = lines

    def apply(self, nonce: int) -> None:
        stmt = f"{self.indent}let _ = std::hint::black_box({nonce}_usize); {MARKER}\n"
        SourceEdit.active.append(self)
        self.path.write_bytes("".join(self.lines[: self.insert_at] + [stmt] + self.lines[self.insert_at :]).encode())

    def restore(self) -> None:
        self.path.write_bytes(self.original)
        if self in SourceEdit.active:
            SourceEdit.active.remove(self)
        if sha256(self.path.read_bytes()) != self.sha:
            raise SystemExit(f"restored {self.path} does not match its pre-edit SHA-256")


def restore_all() -> None:
    for edit in list(SourceEdit.active):
        edit.restore()


def resolve_test(pkg: str, name: str, features: list[str]) -> str:
    proc = run(["cargo", "nextest", "list", "--locked", "-p", pkg, "--lib", *features, "--message-format", "json",
                "-E", f"test(/(^|::){re.escape(name)}$/)"])
    listing = json.loads(proc.stdout)
    matches = [
        case
        for suite in listing["rust-suites"].values()
        for case, info in suite["testcases"].items()
        if info["filter-match"]["status"] == "matches"
    ]
    if len(matches) != 1:
        raise SystemExit(f"focused test {name} in {pkg} must resolve to one test, found {matches}")
    return matches[0]


def feature_args(pkgs: dict[str, Path], wanted: tuple[str, ...]) -> list[str]:
    """Select each package's declared test features; its inline tests call `test-support` helpers."""
    feats = []
    for pkg, crate in pkgs.items():
        declared = tomllib.loads((crate / "Cargo.toml").read_text()).get("features", {})
        feats += [f"{pkg}/{f}" for f in wanted if f in declared]
    return ["--features", ",".join(feats)] if feats else []


def newest_timing(target: Path, since: float) -> Path | None:
    files = [p for p in (target / "cargo-timings").glob("cargo-timing-*.html") if p.stat().st_mtime >= since]
    return max(files, key=lambda p: p.stat().st_mtime, default=None)


def unit_timings(report: Path) -> dict:
    """Extract the Bifrost, `wyrd-server` lib and `wyrd-server` bin units from a Cargo `--timings` report.

    Times are seconds from build start. `rmeta_time` is Cargo's own field when present, else the end of
    the unit's `frontend` section (metadata is emitted when the frontend finishes).
    """
    m = re.search(r"const UNIT_DATA = (\[.*?\]);\n", report.read_text(), re.S)
    if not m:
        raise SystemExit(f"{report} carries no UNIT_DATA")
    units = {}
    for u in json.loads(m.group(1)):
        if u["name"] in SPLIT:
            key = u["name"].replace("-", "_")
        elif u["name"] == "wyrd-server" and '"bin"' in u["target"]:
            key = "wyrd_server_bin"
        elif u["name"] == "wyrd-server" and not u["target"].strip():
            key = "wyrd_server_lib"
        else:
            continue
        frontend = dict(u.get("sections") or []).get("frontend", {})
        units[key] = {"start": u["start"], "duration": u["duration"], "end": round(u["start"] + u["duration"], 2),
                      "rmeta_time": u.get("rmeta_time", frontend.get("end"))}
    lib, server_bin = units.get("wyrd_server_lib"), units.get("wyrd_server_bin")
    if lib:
        for key, unit in units.items():
            if key not in ("wyrd_server_lib", "wyrd_server_bin"):
                overlap = min(unit["end"], lib["end"]) - max(unit["start"], lib["start"])
                unit["overlap_with_server_lib"] = round(max(0.0, overlap), 2)
        if server_bin:
            server_bin["gap_after_server_lib"] = round(server_bin["start"] - lib["end"], 2)
    return units


def unit_medians(samples: list[dict]) -> dict[str, dict[str, float]]:
    """Median of every per-unit field across a release class's samples."""
    keys = sorted({k for s in samples for k in s.get("units", {})})
    return {
        k: {f: round(statistics.median(vals), 2) for f in UNIT_FIELDS
            if (vals := [s["units"][k][f] for s in samples if s.get("units", {}).get(k, {}).get(f) is not None])}
        for k in keys
    }


def linker_facts() -> str:
    """No repository linker override exists, so the host default applies: rustc's bundled rust-lld when present."""
    sysroot = Path(run(["rustc", "--print", "sysroot"]).stdout.strip())
    lld = next(sysroot.glob("lib/rustlib/*/bin/rust-lld"), None)
    if not lld:
        return "system cc (no rust-lld in sysroot)"
    return "rust-lld: " + run([str(lld), "-flavor", "gnu", "--version"], check=False).stdout.strip()


def host_facts() -> dict:
    cpu = ""
    for cmd in (["lscpu"], ["sysctl", "-n", "machdep.cpu.brand_string"]):
        if shutil.which(cmd[0]):
            out = run(cmd, check=False).stdout
            m = re.search(r"Model name:\s*(.+)", out)
            cpu = (m.group(1) if m else out).strip()
            if cpu:
                break
    ram = os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE")
    return {"os": platform.platform(), "machine": platform.machine(), "cpu": cpu,
            "logical_cpus": os.cpu_count(), "ram_bytes": ram}


def main() -> None:
    names = [c.name for c in CLASSES]
    parser = argparse.ArgumentParser(prog="mise run measure:bifrost:build --")
    parser.add_argument("label")
    parser.add_argument("--classes", help=f"comma-separated subset of: {', '.join(names)} (default: all)")
    parser.add_argument("--samples", type=int, default=SAMPLES, help="timed samples per class after one warm-up")
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9._-]+", args.label):
        parser.error("label must match [A-Za-z0-9._-]+")
    if args.samples < 1:
        parser.error("--samples must be at least 1")
    wanted = args.classes.split(",") if args.classes else names
    if unknown := sorted(set(wanted) - set(names)):
        parser.error(f"unknown classes: {', '.join(unknown)}")
    classes = [c for c in CLASSES if c.name in wanted]
    out = RESULTS / args.label
    if out.exists():
        raise SystemExit(f"{out} already exists; choose a new label")
    (out / "timings").mkdir(parents=True)
    for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        signal.signal(sig, lambda s, _f: sys.exit(128 + s))

    layout, pkgs = detect_packages()
    target = Path(json.loads(run(["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"]).stdout)
                  ["target_directory"])
    pkg_args = [a for p in pkgs for a in ("-p", p)]
    tree = run(["cargo", "tree", "--locked", *pkg_args, "-p", "wyrd-server", "-e", "features", "--prefix", "depth"])
    (out / "feature-graph.txt").write_text(tree.stdout)
    release_tree = None
    if any(c.command == "release" for c in classes):
        release_tree = run(["cargo", "tree", "--locked", "-p", "wyrd-server", "--features", "wyrd-server/bench",
                            "-p", "wyrd-capacity", "-e", "features", "--prefix", "depth"]).stdout
        (out / "release-feature-graph.txt").write_text(release_tree)
    status = run(["git", "status", "--porcelain"]).stdout
    summary = {
        "label": args.label,
        "layout": layout,
        "packages": list(pkgs),
        "git_head": run(["git", "rev-parse", "HEAD"]).stdout.strip(),
        "git_dirty_paths": len(status.splitlines()),
        "rustc": run(["rustc", "-vV"]).stdout.strip(),
        "cargo": run(["cargo", "--version"]).stdout.strip(),
        "nextest": run(["cargo", "nextest", "--version"]).stdout.strip().splitlines()[0],
        "linker": linker_facts(),
        "host": host_facts(),
        "target_dir": str(target),
        "feature_graph_sha256": sha256(tree.stdout.encode()),
        "release_feature_graph_sha256": sha256(release_tree.encode()) if release_tree else None,
        "release_env": None,  # effective RUSTFLAGS and CARGO_PROFILE_RELEASE_* echoed by bench:build:release
        "samples_per_class": args.samples,
        "warmups_per_class": 1,
        "classes": [],
    }

    try:
        for cls in classes:
            measure(cls, pkgs, pkg_args, target, out, summary, args.samples)
    finally:
        restore_all()
    write_summary(out, summary)
    print(f"wrote {out / 'summary.json'}")


def measure(cls: Class, pkgs: dict[str, Path], pkg_args: list[str], target: Path, out: Path, summary: dict,
            n_samples: int) -> None:
    """Run one warm-up and `n_samples` timed samples, persisting the summary after each one."""
    edit = SourceEdit(cls.edit, pkgs) if cls.edit else None
    extra_env = {"WYRD_BENCH_BUILD_TIMINGS": "1"} if cls.command == "release" else None
    exact_test = None
    if cls.command == "check":
        cmd = ["cargo", "check", "--locked", *pkg_args, "--lib", "--message-format=json", "--timings"]
    elif cls.command == "server":
        cmd = ["cargo", "build", "--locked", "-p", "wyrd-server", "--bin", "wyrd-server", "--timings"]
    elif cls.command == "test_compile":
        cmd = ["cargo", "test", "--locked", *pkg_args, *feature_args(pkgs, ("test-support", "bench-support")), "--no-run",
               "--timings"]
    elif cls.command == "release":
        cmd = ["mise", "run", "bench:build:release"]
    else:
        cmd = None  # resolved after the warm-up edit below
    samples = []
    result = {
        "class": cls.name,
        "command": None,
        "edit_file": str(edit.path.relative_to(ROOT)) if edit else None,
        "edit_package": edit.package if edit else None,
        "edit_anchor": cls.edit.anchor if cls.edit else None,
        "pre_edit_sha256": edit.sha if edit else None,
        "focused_test": None,
        "warmup_s": None,
        "samples": samples,
        "timing_html": None,
    }
    summary["classes"].append(result)
    print(f"== {cls.name}", flush=True)
    for n in range(n_samples + 1):
        start_wall = time.time()
        start = time.perf_counter()
        if edit:
            edit.apply(nonce=n)
        elif cls.command == "test_compile":
            for crate in pkgs.values():
                os.utime(crate / "src/lib.rs")  # benign touch: bytes unchanged
        try:
            if cmd is None:
                features = feature_args({edit.package: pkgs[edit.package]}, ("test-support",))
                exact_test = resolve_test(edit.package, cls.test, features)
                cmd = ["cargo", "nextest", "run", "--locked", "-p", edit.package, "--lib", *features,
                       "--no-tests=fail", "--timings", "-E", f"test(={exact_test})"]
            proc = run(cmd, extra_env=extra_env)
            seconds = time.perf_counter() - start
        finally:
            if edit:
                edit.restore()
        recompiled = sorted(set(COMPILING.findall(proc.stderr)))
        if cls.command == "check":
            fresh_false = sorted({
                json.loads(line)["target"]["name"]
                for line in proc.stdout.splitlines()
                if line.startswith("{") and '"compiler-artifact"' in line and '"fresh":false' in line
            })
            recompiled = sorted(set(recompiled) | set(fresh_false))
        timing = newest_timing(RELEASE_TARGET if cls.command == "release" else target, start_wall)
        result["command"], result["focused_test"] = " ".join(cmd), exact_test
        if cls.command == "release":
            if not timing:
                raise SystemExit(f"{cls.name}: bench:build:release wrote no Cargo timing report")
            summary["release_env"] = dict(RELEASE_ENV.findall(proc.stderr))
        if n == 0:
            result["warmup_s"] = round(seconds, 3)
            print(f"   warm-up {seconds:.2f}s", flush=True)
            write_summary(out, summary)
            continue
        if timing and n == n_samples:
            # Cargo's report carries trailing whitespace; strip it so the evidence passes `git diff --check`.
            html = "".join(line.rstrip() + "\n" for line in timing.read_text().splitlines())
            (out / "timings" / f"{cls.name}.html").write_text(html)
            result["timing_html"] = f"timings/{cls.name}.html"
        sample = {"sample": n, "seconds": round(seconds, 3), "recompiled": recompiled,
                  "source_sha256_restored": edit is None or sha256(edit.path.read_bytes()) == edit.sha}
        if cls.command == "release":
            sample["units"] = unit_timings(timing)
        samples.append(sample)
        secs = [s["seconds"] for s in samples]
        result.update(median_s=round(statistics.median(secs), 3), min_s=min(secs), max_s=max(secs),
                      recompiled_union=sorted({c for s in samples for c in s["recompiled"]}))
        if cls.command == "check":
            result["zero_recompilation"] = all(not s["recompiled"] for s in samples)
        if cls.command == "release":
            result["unit_medians"] = unit_medians(samples)
        write_summary(out, summary)
        units = " ".join(f"{k}={u['duration']:.1f}s@{u['start']:.1f}" for k, u in sample.get("units", {}).items())
        print(f"   sample {n}: {seconds:.2f}s recompiled={recompiled} {units}", flush=True)


def write_summary(out: Path, summary: dict) -> None:
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    done = [c for c in summary["classes"] if c["samples"]]
    rows = [
        f"| `{c['class']}` | {c['median_s']:.2f} | {c['min_s']:.2f} | {c['max_s']:.2f} | "
        f"{', '.join(f'{s:.2f}' for s in (x['seconds'] for x in c['samples']))} | "
        f"{', '.join(c['recompiled_union']) or 'none'} |"
        for c in done
    ]
    unit_rows = [
        f"| `{c['class']}` | `{k}` | " + " | ".join(f"{u[f]:.2f}" if f in u else "-" for f in UNIT_FIELDS) + " |"
        for c in done
        for k, u in c.get("unit_medians", {}).items()
    ]
    host = summary["host"]
    md = [
        f"# Bifrost build timings: `{summary['label']}`",
        "",
        f"- Layout: {summary['layout']} ({', '.join(summary['packages'])})",
        f"- HEAD: `{summary['git_head']}` with {summary['git_dirty_paths']} dirty paths",
        f"- Toolchain: {summary['cargo']}; {summary['nextest']}",
        f"- Linker: {summary['linker']}",
        f"- Release env: {summary['release_env']}",
        f"- Host: {host['cpu']}, {host['logical_cpus']} logical CPUs, "
        f"{host['ram_bytes'] / 2**30:.1f} GiB, {host['os']}",
        f"- Method: one warm-up and {summary['samples_per_class']} timed samples per class against the warm target "
        "directory; edit classes time edit-to-completion and restore and SHA-256-verify the source after every "
        "sample. `warm_test_compile` touches each package's `src/lib.rs` (bytes unchanged) before compiling. "
        "Focused unit tests enable the owning package's `test-support` feature, which its inline tests require. "
        "Cargo timing HTML is the last sample's. Release classes run `bench:build:release` with "
        "`WYRD_BENCH_BUILD_TIMINGS=1` and parse every sample's Cargo timing report.",
        "",
        "| Class | Median s | Min s | Max s | Samples s | Recompiled crates |",
        "|---|---:|---:|---:|---|---|",
        *rows,
        "",
    ]
    if unit_rows:
        md += [
            "Per-unit release medians, seconds from build start (`rmeta_time` is relative to the unit's start):",
            "",
            "| Class | Unit | Start | Duration | rmeta | Overlap with server lib | Gap after server lib |",
            "|---|---|---:|---:|---:|---:|---:|",
            *unit_rows,
            "",
        ]
    (out / "summary.md").write_text("\n".join(md))


if __name__ == "__main__":
    main()
