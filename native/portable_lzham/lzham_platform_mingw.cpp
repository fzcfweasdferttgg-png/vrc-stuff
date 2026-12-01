// MinGW/Clang compatibility for stable LZHAM's lzham_platform.cpp.
// MinGW supplies sprintf_s/vsprintf_s; upstream's non-MSVC fallbacks would redefine them.
// The upstream source remains unmodified and lzham_platform.cpp is omitted from this build.
#include "lzham_core.h"

bool lzham_is_debugger_present(void)
{
    return IsDebuggerPresent() != 0;
}

void lzham_debug_break(void)
{
    DebugBreak();
}

void lzham_output_debug_string(const char *text)
{
    OutputDebugStringA(text);
}
