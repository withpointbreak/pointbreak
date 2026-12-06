#!/usr/bin/env python3
"""Exercise the real SQLite build script with kache. Run: just sqlite-build-admission-test.

Builds only pointbreak-libsqlite3-sys in this worktree's target. Keeps command logs, probe
outputs and result.json below target/sqlite-build-admission/<unique run>.
Failures distinguish Cargo/tool setup from the expected private-ABI refusals.
This is build-admission evidence, not Pointbreak/native ownership qualification.
"""
import datetime
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PROVIDER = "pointbreak-libsqlite3-sys"


def main():
    target = ROOT / "target"
    target.mkdir(exist_ok=True)
    runs = target / "sqlite-build-admission"
    runs.mkdir(exist_ok=True)
    output = Path(tempfile.mkdtemp(prefix="run-", dir=runs))
    results = {"started": datetime.datetime.now(datetime.timezone.utc).isoformat(),
               "selftest_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
               "cases": [], "passed": False}
    print(f"Retained build-admission evidence: {output}", flush=True)

    def run(name, args, env, cwd=ROOT):
        completed = subprocess.run(args, cwd=cwd, env=env, capture_output=True)
        (output / f"{name}.stdout").write_bytes(completed.stdout)
        (output / f"{name}.stderr").write_bytes(completed.stderr)
        results["cases"].append({"name": name, "argv": [str(a) for a in args],
                                 "exit_code": completed.returncode})
        return completed, (completed.stdout + completed.stderr).decode(errors="replace")

    try:
        kache = shutil.which("kache")
        assert kache, "kache must be installed and on PATH"
        env = dict(os.environ, RUSTC_WRAPPER=kache, CC_KNOWN_WRAPPER_CUSTOM="kache")
        # Cargo still reads normal configuration; no cache disabling or target override.
        rustc, _ = run("host", ["rustc", "-vV"], env)
        assert rustc.returncode == 0, "rustc host query failed"
        host = next(line.removeprefix("host: ") for line in rustc.stdout.decode().splitlines()
                    if line.startswith("host: "))
        meta, _ = run("metadata", ["cargo", "metadata", "--locked", "--format-version=1",
                                   "--filter-platform", host], env)
        assert meta.returncode == 0, "Cargo metadata failed"
        metadata = json.loads(meta.stdout)
        assert Path(metadata["target_directory"]).resolve() == target.resolve(), \
            "use this worktree's own target directory"
        provider, = [pkg for pkg in metadata["packages"] if pkg.get("links") == "sqlite3"]
        assert provider["name"] == PROVIDER, "unexpected SQLite provider"
        source = Path(provider["manifest_path"]).with_name("build.rs")
        results.update(package_id=provider["id"], source_sha256=hashlib.sha256(source.read_bytes()).hexdigest())
        windows = host.endswith("-pc-windows-msvc")
        assert windows or host.endswith("-apple-darwin"), "private ABI requires macOS or Windows MSVC"
        compiler = "cl" if windows else "cc"
        env.update(HOST_CC=f"kache {compiler}", HOST_CXX=f"kache {'cl' if windows else 'c++'}")
        cargo_check = ["cargo", "check", "--locked", "-p", PROVIDER, "--message-format=json"]
        built, text = run("cargo-check", cargo_check, env)
        assert built.returncode == 0, "configured kache Cargo check failed; see cargo-check logs"
        messages = [json.loads(line) for line in built.stdout.splitlines() if line.startswith(b"{")]
        artifact = next(m for m in messages if m.get("reason") == "compiler-artifact"
                        and m["target"]["kind"] == ["custom-build"]
                        and m["package_id"] == provider["id"]
                        and Path(m["target"]["src_path"]).resolve() == source.resolve())
        features = artifact["features"]
        assert {"pointbreak-private-abi", "bundled", "bundled_bindings"} <= set(features)
        script = Path(artifact.get("executable") or artifact["filenames"][0])
        assert script.is_file(), "Cargo did not identify its actual build-script executable"
        results.update(build_script=str(script), features=features, host=host,
                       build_script_sha256=hashlib.sha256(script.read_bytes()).hexdigest())
        header = output / "harmless.h"
        header.write_text("/* existing harmless preinclude for compiler-family detection */\n")
        response = output / "valid.rsp"
        response.write_text(("/D" if windows else "-D") + "SQLITE_THREADSAFE=0\n")

        def probe(name, changes, refusal=None, wrapper="kache"):
            case_env = dict(env, **changes)
            # cc tracks HOST_CC and trims whitespace. A distinct spelling makes
            # Cargo and its build-script cache invalidate the successful result
            # without changing compiler arguments or disabling either cache.
            if refusal:
                case_env["HOST_CC"] += " "
            # Cargo hides successful registry dependency warnings at normal verbosity.
            args = cargo_check if refusal else [*cargo_check, "-vv"]
            completed, text = run(name, args, case_env)
            if refusal:
                assert completed.returncode != 0 and refusal in text, \
                    f"{name}: expected the SQLite guard diagnostic {refusal!r}; see retained logs"
            else:
                assert completed.returncode == 0, f"{name}: supported wrapper rejected; see retained logs"
                compiler_warnings = [line.split("private SQLite compiler: ", 1)[1]
                                     for line in completed.stderr.decode(errors="replace").splitlines()
                                     if "private SQLite compiler: " in line]
                expected_pair = f'{json.dumps(wrapper, ensure_ascii=False)} {json.dumps(compiler)}'
                warning = next((line for line in compiler_warnings if expected_pair in line), None)
                assert warning is not None, f"{name}: missing wrapper/compiler pair {expected_pair}"
                for macro in ["SQLITE_CORE", "SQLITE_THREADSAFE", "SQLITE_ENABLE_API_ARMOR",
                              "SQLITE_POINTBREAK_PRIVATE_ABI"]:
                    assert macro in warning, f"{name}: missing required compiler macro {macro}"
            results["cases"][-1]["inputs"] = dict(changes, HOST_CC=case_env["HOST_CC"])
            results["cases"][-1]["expected_refusal"] = refusal
            results["cases"][-1]["passed"] = True
            print(f"PASS {name}", flush=True)

        probe("kache-host-config", {})
        # An absolute wrapper path also uses cc's parser, not a local basename allowlist.
        probe("kache-absolute-wrapper", {"HOST_CC": f"{kache} {compiler}"}, wrapper=kache)
        for name, value in [("CFLAGS", ""), (f"CFLAGS_{host}", "-DSQLITE_THREADSAFE=0"),
                            (f"CFLAGS_{host.replace('-', '_')}", "-fpack-struct=1"),
                            ("HOST_CPPFLAGS", "-include harmless.h"), ("TARGET_CXXFLAGS", "-O0"),
                            ("CL", "/DSQLITE_THREADSAFE=0"), ("_CL_", "/USQLITE_CORE"),
                            ("LIBSQLITE3_FLAGS", "SQLITE_OMIT_WAL"), ("CPATH", str(output))]:
            probe("reject-" + name, {name: value}, "private SQLite ABI: external compiler configuration")
        probe("reject-engine-env", {"SQLITE_HISTORY": "unused"}, "private SQLite ABI: external engine configuration")
        probe("reject-system-sqlite", {"LIBSQLITE3_SYS_USE_PKG_CONFIG": "1"}, "private SQLite ABI requires bundled SQLite")
        cc_flags = [("macro", "/DSQLITE_THREADSAFE=0"), ("undef", "/USQLITE_CORE"),
                    ("preinclude", f"/FI{header}"), ("response", f"@{response}"),
                    ("abi", "/Zp1")] if windows else [
                    ("macro", "-DSQLITE_THREADSAFE=0"), ("undef", "-USQLITE_CORE"),
                    ("preinclude", f"-include {header}"), ("response", f"@{response}"),
                    ("abi", "-fpack-struct=1")]
        for name, flag in cc_flags:
            probe("reject-cc-" + name, {"HOST_CC": f"kache {compiler} {flag}"},
                  "private SQLite ABI: external compiler arguments in CC")
        results["passed"] = True
    except Exception as error:
        results["error"] = str(error)
        raise
    finally:
        results["ended"] = datetime.datetime.now(datetime.timezone.utc).isoformat()
        (output / "result.json").write_text(json.dumps(results, indent=2) + "\n")


if __name__ == "__main__":
    main()
