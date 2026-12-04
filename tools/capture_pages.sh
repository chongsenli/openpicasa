#!/usr/bin/env bash
# 一次抓齐 5 个页面的窗口帧缓冲（只在解锁且窗口能拿到帧时才有效）。
set -uo pipefail
cd "$(dirname "$0")/.."
bin="./target/release/OpenPicasa"
out="${1:-/tmp}"
locked=$(timeout 8 gdbus call --session --dest org.gnome.ScreenSaver \
  --object-path /org/gnome/ScreenSaver --method org.gnome.ScreenSaver.GetActive 2>&1)
# 锁屏只影响「窗口是否可见」，X11 后端不受影响；这里只提示，不阻断。
case "$locked" in
  "(true"*) echo "（屏幕处于锁定状态，改走 X11 后端截图）" ;;
esac

shoot() {
  local name="$1" out_png="$2"; shift 2
  rm -f "$out_png"
  # 走 Xwayland：Wayland 会话锁屏时合成器不再给帧回调，截图会永远等下去；
  # X11 后端直接渲染到窗口，锁屏也能拿到这一帧（实测可行）。
  env -u WAYLAND_DISPLAY DISPLAY=:0 XDG_SESSION_TYPE=x11 "$@" \
    OPENPICASA_NO_STARTUP_SCAN=1 \
    OPENPICASA_SCREENSHOT="$out_png" OPENPICASA_SCREENSHOT_WARMUP="${WARMUP:-80}" \
    timeout 180 "$bin" >"/tmp/cap-$name.log" 2>&1
  local rc=$?
  if [[ -s "$out_png" ]]; then
    echo "✅ $name -> $out_png"
  else
    echo "❌ $name 失败（exit=$rc，无 PNG）"
  fi
}

shoot main      "$out/cap-main.png"
shoot viewer    "$out/cap-viewer.png"    OPENPICASA_OPEN_INDEX=0
shoot editor    "$out/cap-editor.png"    OPENPICASA_EDIT_INDEX=0
shoot settings  "$out/cap-settings.png"  OPENPICASA_OPEN_SETTINGS=1
shoot indexmgr  "$out/cap-indexmgr.png"  OPENPICASA_OPEN_INDEX_MGR=1
