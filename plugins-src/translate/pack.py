"""把编译好的翻译插件 exe、OCR worker 与 package/ 目录打包为内置插件 zip。"""
import pathlib
import sys
import zipfile

root = pathlib.Path(__file__).resolve().parent
repo = root.parent.parent
plugin_exe = repo / "target" / "release" / "zephin-plugin-translate.exe"
worker_candidates = [
    repo / "target" / "ocr-worker" / "release" / "zephin-translate-ocr.exe",
    repo / "plugins-src" / "translate-ocr" / "target" / "release" / "zephin-translate-ocr.exe",
]
worker_exe = next((p for p in worker_candidates if p.is_file()), None)
out = repo / "assets" / "plugins" / "translate-0.1.0.zip"
if not plugin_exe.is_file():
    sys.exit(f"缺少插件可执行文件：{plugin_exe}（先运行 cargo build --release -p zephin-plugin-translate）")
if worker_exe is None:
    sys.exit("缺少 OCR worker：先运行 cargo +nightly-2026-09-08 build --release --manifest-path plugins-src/translate-ocr/Cargo.toml（CARGO_TARGET_DIR=target/ocr-worker）")
out.parent.mkdir(parents=True, exist_ok=True)
pkg = root / "package"
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for path in sorted(pkg.rglob("*")):
        if path.is_file():
            z.write(path, path.relative_to(pkg).as_posix())
    z.write(plugin_exe, "plugin.exe")
    z.write(worker_exe, "ocr-worker.exe")
print(out, out.stat().st_size)
