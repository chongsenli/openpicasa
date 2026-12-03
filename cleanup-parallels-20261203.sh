#!/bin/bash
# Parallels Desktop 卸载残留清理（需 root，经 osascript 提权执行）2026-12-03
set -u
echo "=== Parallels 残留清理 $(date '+%F %T') ==="

if [ -d "/Applications/Parallels Desktop.app" ]; then
  echo "ABORT: Parallels Desktop 仍安装，拒绝清理"; exit 1
fi

echo "--- 悬空符号链接 ---"
for l in prlexec prl_disk_tool prlcore2dmp prlsrvctl prlctl prl_convert prl_perf_ctl; do
  p="/usr/local/bin/$l"
  if [ -L "$p" ]; then
    tgt=$(readlink "$p")
    if [ ! -e "$tgt" ]; then
      /bin/rm -f "$p" && echo "  已删除 $p -> $tgt"
    else
      echo "  跳过（目标存在）$p -> $tgt"
    fi
  else
    echo "  不存在 $p"
  fi
done

echo "--- 系统级配置 ---"
if [ -d "/Library/Preferences/Parallels" ]; then
  /bin/rm -rf "/Library/Preferences/Parallels" && echo "  已删除 /Library/Preferences/Parallels (44K)"
else
  echo "  不存在 /Library/Preferences/Parallels"
fi

echo "--- 复验 ---"
FAIL=0
for l in prlexec prl_disk_tool prlcore2dmp prlsrvctl prlctl prl_convert prl_perf_ctl; do
  [ -e "/usr/local/bin/$l" ] || [ -L "/usr/local/bin/$l" ] && { echo "  ❌ 仍存在 /usr/local/bin/$l"; FAIL=1; }
done
[ -d "/Library/Preferences/Parallels" ] && { echo "  ❌ 仍存在 /Library/Preferences/Parallels"; FAIL=1; }
[ "$FAIL" -eq 0 ] && echo "  ✅ 全部清理完成"
echo "--- 反向校验：不应影响在用组件 ---"
[ -d "/Applications/Clash Verge.app" ] && echo "  ✅ Clash Verge 仍在" || echo "  ⚠️ 检查 Clash Verge"
[ -e "/Library/PrivilegedHelperTools/com.microsoft.office.licensingV3.helper" ] && echo "  ✅ Office 授权 helper 仍在" || echo "  ⚠️ 检查 Office helper"
echo "=== 结束 ==="
