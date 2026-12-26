#!/bin/bash
# Every host binary must be static and must start on an Ivy Bridge CPU model.
# This only covers the code paths that run; the selftest on real hardware is the proof.
set -euo pipefail
cd /stage/bin
q() { qemu-x86_64-static -cpu IvyBridge-v1 "$@" >/dev/null 2>&1; }

# Control: the emulator must reject an AVX2 instruction, or the test proves nothing.
# The bytes are a minimal ELF that runs `vpaddd ymm0,ymm0,ymm0` and exits.
printf '\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x02\0\x3e\0\x01\0\0\0\x78\0\x40\0\0\0\0\0\x40\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x40\0\x38\0\x01\0\0\0\0\0\0\0\x01\0\0\0\x05\0\0\0\0\0\0\0\0\0\0\0\0\0\x40\0\0\0\0\0\0\0\x40\0\0\0\0\0\x85\0\0\0\0\0\0\0\x85\0\0\0\0\0\0\0\0\x10\0\0\0\0\0\0\xc5\xfd\xfe\xc0\xb8\x3c\0\0\0\x31\xff\x0f\x05' > /tmp/avx2
chmod +x /tmp/avx2
if q /tmp/avx2; then echo "FAIL: control AVX2 program ran; CPU emulation is not enforcing"; exit 1; fi

fail=0
for bin in *; do
  headers=$(readelf -ld "$bin" 2>/dev/null)
  if [[ $headers == *INTERP* || $headers == *'(NEEDED)'* ]]; then
    echo "  FAIL $bin is dynamically linked"; fail=1; continue
  fi
  if q "./$bin" --version; then echo "  ok   $bin"; else echo "  FAIL $bin does not run on Ivy Bridge"; fail=1; fi
done
exit $fail
