#!/usr/bin/env bash
# ==============================================================================
# Скрипт кросс-компиляции Sentinel Station под ARMv7 (Яндекс Станция)
# ==============================================================================
set -e

TARGET="${TARGET:-armv7-unknown-linux-gnueabihf}"
echo "=== Кросс-компиляция Sentinel Station под $TARGET ==="

# Проверка наличия утилиты cross
if command -v cross >/dev/null 2>&1; then
    echo "[*] Использование утилиты 'cross'..."
    cross build --target "$TARGET" --release
else
    echo "[!] Утилита 'cross' не найдена. Попытка сборки через cargo (требуется arm-linux-gnueabihf тулчейн и ALSA dev/stub)..."
    rustup target add "$TARGET"
    if [ -x "./scripts/fake-pkg-config.sh" ] && [ -d "./libs/armv7" ]; then
        export PKG_CONFIG="$(pwd)/scripts/fake-pkg-config.sh"
        export PKG_CONFIG_ALLOW_CROSS=1
        export SENTINEL_ARCH="armv7"
    fi
    cargo build --target "$TARGET" --release
fi

OUTPUT_BIN="target/$TARGET/release/sentinel-station"
if [ -f "$OUTPUT_BIN" ]; then
    echo ""
    echo "[+] Успешно собран бинарник: $OUTPUT_BIN"
    ls -lh "$OUTPUT_BIN"
    echo ""
    echo "Для отправки на колонку по SCP используйте:"
    echo "    scp $OUTPUT_BIN root@<IP_КОЛОНКИ>:/data/opt/sentinel-station/bin/sentinel-station"
fi
