"""Build an isolated, single-path test host. The packaged viewer keeps normal path selection."""
import json
from pathlib import Path
import shutil
import subprocess


def single_path_host(folder):
    repo = Path(__file__).resolve().parents[2]
    project = folder / "single-path-host"
    project.mkdir()
    for name in ("Cargo.lock", "Cargo.toml"):
        shutil.copyfile(repo / name, project / name)
    shutil.copytree(repo / "crates", project / "crates")
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--offline", "--format-version=1", "--filter-platform=x86_64-pc-windows-msvc"], cwd=repo))
    manifest = next(Path(p["manifest_path"]) for p in metadata["packages"] if p["name"] == "iroh")
    shutil.copytree(manifest.parent, folder / "iroh")
    # Iroh 1.5's public builder ignores requests to disable multipath. The test host
    # must decline the extension at handshake or both peers silently bypass the UDP
    # shaper over loopback. Only the isolated host dependency gets these two settings.
    settings = folder / "iroh/src/endpoint/quic.rs"
    source = settings.read_text(encoding="utf8")
    for name, default in (("max_concurrent_multipath_paths", "MAX_MULTIPATH_PATHS"),
                          ("max_remote_nat_traversal_addresses", "MAX_QNT_ADDRESSES")):
        original = f"cfg.{name}({default});"
        assert source.count(original) == 1
        source = source.replace(original, f"cfg.{name}(0);")
    settings.write_text(source, encoding="utf8")
    with (project / "Cargo.toml").open("a", encoding="utf8") as f:
        f.write('\n[patch.crates-io]\niroh = { path = "../iroh" }\n')
    # Reuse dependency build products. Avoid overwriting the workspace daemon binary.
    with (project / "crates/koko-daemon/Cargo.toml").open("a", encoding="utf8") as f:
        f.write('\n[[bin]]\nname = "audio-fixture-host"\npath = "src/main.rs"\n')
    target = repo / "target"
    subprocess.run(["cargo", "build", "--offline", "-p", "koko-daemon",
                    "--bin", "audio-fixture-host", "--target-dir", str(target)],
                   cwd=project, check=True)
    return target / "debug/audio-fixture-host.exe"
