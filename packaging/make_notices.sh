#!/usr/bin/env bash
# 生成第三方许可清单（THIRD-PARTY-NOTICES.txt）。
#
# 为什么要有这个脚本：MIT / Apache-2.0 / BSD 都要求「分发时附带版权与许可声明」。
# 手工维护 480 个包必错，所以每次出包前从 `cargo metadata` 现生成，跟版本号一起走。
#
# 用法：./packaging/make_notices.sh [输出路径]
set -euo pipefail
cd "$(dirname "$0")/.."

OUT="${1:-dist/THIRD-PARTY-NOTICES.txt}"
mkdir -p "$(dirname "$OUT")"

python3 - "$OUT" <<'PY'
import json, subprocess, sys, textwrap

out_path = sys.argv[1]
meta = json.loads(subprocess.run(
    ["cargo", "metadata", "--format-version", "1", "--all-features"],
    check=True, capture_output=True, text=True).stdout)
nodes = {n["id"] for n in meta["resolve"]["nodes"]}
pkgs = sorted((p for p in meta["packages"] if p["id"] in nodes), key=lambda p: p["name"].lower())

lines = []
lines.append("OpenPicasa 第三方组件许可清单")
lines.append("=" * 40)
lines.append("")
lines.append("本程序以 Rust 编写，链接了下列第三方 crate。各组件版权归其作者所有，")
lines.append("按各自的许可证分发。完整许可证文本见各 crate 源码包，或 https://spdx.org/licenses/。")
lines.append("")
lines.append(f"组件总数：{len(pkgs)}")
lines.append("")
lines.append(f"{'组件':<38}{'版本':<14}{'许可证'}")
lines.append("-" * 96)
for p in pkgs:
    lic = p.get("license") or ("见 LICENSE 文件" if p.get("license_file") else "未声明")
    lines.append(f"{p['name']:<38}{p['version']:<14}{lic}")
lines.append("")
lines.append("内嵌字体")
lines.append("-" * 96)
lines.append("egui 默认字体（Ubuntu-Light、NotoEmoji-Regular、Hack）随 egui/epaint 一起分发：")
lines.append("  Ubuntu Font Licence 1.0 —— https://ubuntu.com/legal/font-licence")
lines.append("  SIL Open Font License 1.1 —— https://openfontlicense.org")
lines.append("  MIT —— Hack 字体")
lines.append("")
lines.append("需要重点关注的许可证")
lines.append("-" * 96)
lines.append("LGPL-2.1：rawler（RAW 解码）。静态链接分发时，需要提供可重链接的目标文件")
lines.append("          或同等的重新链接手段；本项目在仓库内提供完整源码与构建脚本。")
lines.append("AGPL：已在 M6.1 移除（原先的 heic crate 换成 macOS 系统 ImageIO）。")
lines.append("")

open(out_path, "w", encoding="utf-8").write("\n".join(lines))
print(f"已生成 {out_path}（{len(pkgs)} 个组件）")
PY
