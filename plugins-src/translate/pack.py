"""把编译好的翻译插件 exe 与 package/ 目录打包为内置插件 zip。

共享 OCR worker 不再打进插件包，由宿主人共享运行时（shared/runtimes/ocr-worker）
按需下载，旧的同目录 ocr-worker.exe 仍可被兼容读取。
"""
import json
import pathlib
import sys
import zipfile

root = pathlib.Path(__file__).resolve().parent
repo = root.parent.parent
plugin_exe = repo / "target" / "release" / "zephin-plugin-translate.exe"
version = json.loads((root / "package" / "zephin-plugin.json").read_text(encoding="utf-8"))["version"]
out = repo / "assets" / "plugins" / f"translate-{version}.zip"
if not plugin_exe.is_file():
    sys.exit(f"缺少插件可执行文件：{plugin_exe}（先运行 cargo build --release -p zephin-plugin-translate）")
out.parent.mkdir(parents=True, exist_ok=True)
pkg = root / "package"
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for path in sorted(pkg.rglob("*")):
        if path.is_file():
            z.write(path, path.relative_to(pkg).as_posix())
    z.write(plugin_exe, "plugin.exe")
print(out, out.stat().st_size)
