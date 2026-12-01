# LZHAM provenance and build compatibility

## Pinned upstream

- Project: LZHAM stable v1.0 codec
- Upstream: https://github.com/richgel999/lzham_codec
- Revision: `d379b1f9121e2197881c61cfc4713c78848bdfe7` (2022-01-03)
- License: public domain; see `native/third_party/lzham/LICENSE`
- `lzham_get_version()` returns `0x1010` for this revision.

Only the public `lzham.h` header, required compressor/decompressor/library translation units and their headers, and the license are vendored. Upstream examples, tests, project files, CMake files, and the 7-Zip plugin are not included.

## Source-only compatibility adjustments

The vendored upstream files are byte-for-byte copies of the pinned revision. The build differs as follows:

- `WIN32` is defined so stable LZHAM selects its Windows platform path.
- Upstream `lzhamdecomp/lzham_platform.cpp` is not built. Its non-MSVC `sprintf_s`/`vsprintf_s` fallbacks redefine functions already provided by MinGW. `native/portable_lzham/lzham_platform_mingw.cpp` supplies only the debugger/debug-output functions and uses the Win32 API; MinGW supplies the secure CRT functions.
- The packager uses Unicode `wmain()` and converts command-line arguments to UTF-8. The compiler command includes `-municode`.
- The build uses Zig's Clang frontend with C++03, optimization, and `-fno-strict-aliasing`, then links Windows `psapi` and `bcrypt` libraries.

These are build/harness compatibility changes, not patches to the pinned upstream codec sources. No delta support, runtime importer, source-launcher integration, SFX, or 7-Zip plugin integration is included.
