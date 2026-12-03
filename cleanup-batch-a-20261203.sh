#!/bin/bash
# Mac 安全清理 · 批次 A（用户级路径）2026-12-03
# 前置：OpenPicasa / Arc / Chrome / GitKraken / ElyDoc 均未运行（已 pgrep 复核）
set -u
HOME_DIR="$HOME"
APP="$HOME_DIR/Library/Application Support/app.openpicasa"
DB="$APP/library.sqlite"
LOG="$HOME_DIR/Documents/OpenPIcasa/cleanup-batch-a-20261203.log"

exec > >(tee -a "$LOG") 2>&1
echo "===== 开始 $(date '+%F %T') ====="
df -h /System/Volumes/Data | tail -1

exists() { [ -e "$1" ] || [ -L "$1" ]; }
size_of() { du -sh "$1" 2>/dev/null | cut -f1; }

echo
echo "---- [1/6] OpenPicasa 数据库 VACUUM ----"
if pgrep -x OpenPicasa >/dev/null 2>&1; then
  echo "ABORT: OpenPicasa 在运行，跳过 VACUUM 与后续步骤"
  exit 1
fi
BEFORE_BYTES=$(stat -f%z "$DB")
echo "整理前文件大小: $(echo "scale=2; $BEFORE_BYTES/1073741824" | bc) GB"
echo "quick_check: $(sqlite3 "$DB" 'PRAGMA quick_check;' | head -1)"
echo "页统计: $(sqlite3 "$DB" 'PRAGMA page_count;') 页 / 空闲 $(sqlite3 "$DB" 'PRAGMA freelist_count;') 页"
for t in photos thumbs folders tags albums; do printf "  行数 %-8s %s\n" "$t" "$(sqlite3 "$DB" "select count(*) from $t;")"; done

echo "执行 VACUUM ..."
if sqlite3 "$DB" "VACUUM;"; then
  AFTER_BYTES=$(stat -f%z "$DB")
  echo "整理后文件大小: $(echo "scale=2; $AFTER_BYTES/1073741824" | bc) GB"
  echo "quick_check: $(sqlite3 "$DB" 'PRAGMA quick_check;' | head -1)"
  echo "页统计: $(sqlite3 "$DB" 'PRAGMA page_count;') 页 / 空闲 $(sqlite3 "$DB" 'PRAGMA freelist_count;') 页"
  for t in photos thumbs folders tags albums; do printf "  行数 %-8s %s\n" "$t" "$(sqlite3 "$DB" "select count(*) from $t;")"; done
else
  echo "VACUUM 失败，中止后续删除"
  exit 1
fi

echo
echo "---- [2/6] DSH 更新残留 ----"
for p in "$HOME_DIR/Documents/OpenPIcasa/.dsh-update/extracted" \
         "$HOME_DIR/Documents/OpenPIcasa/.dsh-update/DeepSeek-Harness-0.2.2-rc.1-mac-arm64.dmg" \
         "$HOME_DIR/Documents/OpenPIcasa/.dsh-update/deepseek-harness-0.2.2-rc.1-mac-arm64.zip"; do
  if exists "$p"; then echo "  删除 $(size_of "$p")  $p"; /bin/rm -rf "$p"; else echo "  已不存在 $p"; fi
done

echo
echo "---- [3/6] Google 扩展缓存 ----"
p="$HOME_DIR/Library/Application Support/Google/GoogleUpdater/crx_cache"
if exists "$p"; then echo "  删除 $(size_of "$p")  $p"; /bin/rm -rf "$p"; else echo "  已不存在"; fi

echo
echo "---- [4/6] 可再生 Caches ----"
for p in "$HOME_DIR/Library/Caches/Arc" \
         "$HOME_DIR/Library/Caches/Google" \
         "$HOME_DIR/Library/Caches/@genofficeshell-updater" \
         "$HOME_DIR/Library/Caches/app.gmail.shell" \
         "$HOME_DIR/Library/Caches/pnpm" \
         "$HOME_DIR/Library/Caches/GeoServices" \
         "$HOME_DIR/Library/Caches/Homebrew"; do
  if exists "$p"; then echo "  删除 $(size_of "$p")  $p"; /bin/rm -rf "$p"; else echo "  已不存在 $p"; fi
done

echo
echo "---- [5/6] 已卸载应用残留 ----"
for p in "$HOME_DIR/Library/Application Support/GitKrakenCLI" \
         "$HOME_DIR/Library/Application Support/ElyOffice"; do
  if exists "$p"; then echo "  删除 $(size_of "$p")  $p"; /bin/rm -rf "$p"; else echo "  已不存在 $p"; fi
done

echo
echo "---- [6/6] 逐项复验 ----"
FAIL=0
for p in "$HOME_DIR/Documents/OpenPIcasa/.dsh-update/extracted" \
         "$HOME_DIR/Documents/OpenPIcasa/.dsh-update/DeepSeek-Harness-0.2.2-rc.1-mac-arm64.dmg" \
         "$HOME_DIR/Documents/OpenPIcasa/.dsh-update/deepseek-harness-0.2.2-rc.1-mac-arm64.zip" \
         "$HOME_DIR/Library/Application Support/Google/GoogleUpdater/crx_cache" \
         "$HOME_DIR/Library/Caches/Arc" \
         "$HOME_DIR/Library/Caches/Google" \
         "$HOME_DIR/Library/Caches/@genofficeshell-updater" \
         "$HOME_DIR/Library/Caches/app.gmail.shell" \
         "$HOME_DIR/Library/Caches/pnpm" \
         "$HOME_DIR/Library/Caches/GeoServices" \
         "$HOME_DIR/Library/Caches/Homebrew" \
         "$HOME_DIR/Library/Application Support/GitKrakenCLI" \
         "$HOME_DIR/Library/Application Support/ElyOffice"; do
  if exists "$p"; then echo "  ❌ 仍存在: $p"; FAIL=1; fi
done
[ "$FAIL" -eq 0 ] && echo "  ✅ 全部 13 项已不存在"

echo
echo "保留项反向复核（不应被删）:"
for p in "$HOME_DIR/Library/Caches/ms-playwright" \
         "$HOME_DIR/.workbuddy/models/mlx-whisper-large-v3-turbo" \
         "$HOME_DIR/.workbuddy/models/faster-whisper-large-v3" \
         "$HOME_DIR/Library/Application Support/Craft Fonts" \
         "$HOME_DIR/Library/Application Support/Dinorss" \
         "$HOME_DIR/Library/Application Support/mockingbot-studio" \
         "$HOME_DIR/Downloads/同步空间" \
         "$HOME_DIR/Documents/OpenPIcasa/target"; do
  exists "$p" && echo "  ✅ 保留 $(size_of "$p")  $(basename "$p")" || echo "  ⚠️ 丢失 $p"
done

echo
echo "===== 结束 $(date '+%F %T') ====="
df -h /System/Volumes/Data | tail -1
