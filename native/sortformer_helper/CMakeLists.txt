cmake_minimum_required(VERSION 3.24)
project(prototype_1_sortformer_helper VERSION 0.1.0 LANGUAGES C CXX)

# Standalone Sortformer (Nemotron-3-Diarization) helper for prototype-1.
# Adapted from native/vad_helper: it pins vad.cpp + ggml + nlohmann/json by
# source-archive SHA-256. CPU uses vad.cpp's own statically linked kernels;
# the optional Vulkan backend is built as a loadable ggml module
# (ggml-vulkan.dll) beside ggml.dll / ggml-base.dll so CPU-only machines keep
# working when Vulkan or the Vulkan loader is absent. No CUDA, ONNX, OpenMP,
# or Python dependency.
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
if(NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
    set(CMAKE_BUILD_TYPE Release CACHE STRING "" FORCE)
endif()

option(SORTFORMER_HELPER_VULKAN "Build the loadable ggml-vulkan backend" ON)

if(SORTFORMER_HELPER_VULKAN)
    # ggml requires BUILD_SHARED_LIBS for loadable backend modules.
    set(BUILD_SHARED_LIBS ON CACHE BOOL "" FORCE)
    set(GGML_BACKEND_DL ON CACHE BOOL "" FORCE)
    set(GGML_VULKAN ON CACHE BOOL "" FORCE)
else()
    set(BUILD_SHARED_LIBS OFF CACHE BOOL "" FORCE)
    set(GGML_BACKEND_DL OFF CACHE BOOL "" FORCE)
    set(GGML_VULKAN OFF CACHE BOOL "" FORCE)
endif()
set(GGML_OPENMP OFF CACHE BOOL "" FORCE)
set(GGML_CUDA OFF CACHE BOOL "" FORCE)
set(GGML_METAL OFF CACHE BOOL "" FORCE)
set(GGML_HIP OFF CACHE BOOL "" FORCE)
set(GGML_SYCL OFF CACHE BOOL "" FORCE)
set(GGML_CANN OFF CACHE BOOL "" FORCE)
set(GGML_OPENCL OFF CACHE BOOL "" FORCE)
set(GGML_NATIVE OFF CACHE BOOL "" FORCE)
set(GGML_CCACHE OFF CACHE BOOL "" FORCE)

# vad-cpu dispatches generic/AVX2/AVX-512/AVX-512-VNNI kernels at runtime, so a
# portable x86-64 baseline build still uses AVX2 on supported host CPUs.
if(MSVC)
    set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded")
elseif(MINGW)
    # Statically link the MinGW C/C++ runtime (including winpthread) into the
    # executable and every ggml DLL so no libstdc++/libgcc/libwinpthread DLLs
    # need to ship beside native/sortformer_helper/prototype-1-sortformer-helper.exe.
    set(CMAKE_EXE_LINKER_FLAGS "${CMAKE_EXE_LINKER_FLAGS} -static")
    set(CMAKE_SHARED_LINKER_FLAGS "${CMAKE_SHARED_LINKER_FLAGS} -static -static-libgcc -static-libstdc++")
    set(CMAKE_MODULE_LINKER_FLAGS "${CMAKE_MODULE_LINKER_FLAGS} -static -static-libgcc -static-libstdc++")
endif()

include(FetchContent)

FetchContent_Declare(vadcpp
    URL https://github.com/mybigday/vad.cpp/archive/adf856b7e68cc1fff8db5da2688e34b6fb46da7e.zip
    URL_HASH SHA256=248eb6a2c2b6a6ecd103169319c5afce4dbc219ff4d1ece935037b4101c1972e
    DOWNLOAD_EXTRACT_TIMESTAMP FALSE
    SOURCE_SUBDIR cmake-do-not-add-subdirectory
)
FetchContent_MakeAvailable(vadcpp)

# Populate vad.cpp's exact pinned ggml submodule revision into third_party/ggml.
FetchContent_Declare(ggml
    URL https://github.com/ggml-org/ggml/archive/ffa4e8b80930029a35991f94e7c8a93cd67730ab.zip
    URL_HASH SHA256=5fe3098faa48fed1e33c57474ca9ebf403b269f94ceb6d3ca34462fdf1ffd546
    DOWNLOAD_EXTRACT_TIMESTAMP FALSE
    SOURCE_DIR ${vadcpp_SOURCE_DIR}/third_party/ggml
    SOURCE_SUBDIR cmake-do-not-add-subdirectory
)
FetchContent_MakeAvailable(ggml)
# Add ggml (and, with SORTFORMER_HELPER_VULKAN=ON, its shared backend modules) while
# BUILD_SHARED_LIBS matches SORTFORMER_HELPER_VULKAN. libvad itself is added below
# with BUILD_SHARED_LIBS=OFF so the helper links libvad statically.
add_subdirectory(${ggml_SOURCE_DIR} ${ggml_BINARY_DIR})

FetchContent_Declare(nlohmann_json
    URL https://github.com/nlohmann/json/archive/refs/tags/v3.12.0.zip
    URL_HASH SHA256=34660b5e9a407195d55e8da705ed26cc6d175ce5a6b1fb957e701fb4d5b04022
    DOWNLOAD_EXTRACT_TIMESTAMP FALSE
    SOURCE_SUBDIR cmake-do-not-add-subdirectory
)
FetchContent_MakeAvailable(nlohmann_json)
# Header-only usage without running nlohmann/json's own project configuration.
add_library(sortformer_helper_json INTERFACE)
target_include_directories(sortformer_helper_json SYSTEM INTERFACE ${nlohmann_json_SOURCE_DIR}/single_include)
add_library(nlohmann_json::nlohmann_json ALIAS sortformer_helper_json)

# Upstream vad-cpu.cpp calls std::sqrt without including <cmath>, which fails
# on libc++ (llvm-mingw). Apply the exact one-line change from
# patches/vad-cpp-cmath.patch idempotently, verifying the unique anchor.
set(VADCPU_CPP ${vadcpp_SOURCE_DIR}/src/ggml-vad-cpu/vad-cpu.cpp)
file(READ ${VADCPU_CPP} VADCPU_CONTENTS)
string(FIND "${VADCPU_CONTENTS}" "#include <cmath>" VADCPU_CMATH_POS)
if(VADCPU_CMATH_POS EQUAL -1)
    set(VADCPU_ANCHOR "#include <cstdio>\n#include <cstdlib>")
    string(FIND "${VADCPU_CONTENTS}" "${VADCPU_ANCHOR}" VADCPU_ANCHOR_POS)
    if(VADCPU_ANCHOR_POS EQUAL -1)
        message(FATAL_ERROR "vad-cpu.cpp does not match the pinned layout expected by vad-cpp-cmath.patch")
    endif()
    string(REPLACE "${VADCPU_ANCHOR}" "#include <cmath>\n${VADCPU_ANCHOR}" VADCPU_PATCHED "${VADCPU_CONTENTS}")
    file(WRITE ${VADCPU_CPP} "${VADCPU_PATCHED}")
endif()

set(VAD_BUILD_TESTS OFF CACHE BOOL "" FORCE)
set(VAD_BUILD_EXAMPLES OFF CACHE BOOL "" FORCE)
set(VAD_BUILD_BENCH OFF CACHE BOOL "" FORCE)
# ggml and its backend modules were configured above with BUILD_SHARED_LIBS=ON;
# build libvad itself statically so the helper ships only the ggml DLL set.
set(BUILD_SHARED_LIBS OFF CACHE BOOL "" FORCE)
add_subdirectory(${vadcpp_SOURCE_DIR} ${CMAKE_CURRENT_BINARY_DIR}/vadcpp)
if(SORTFORMER_HELPER_VULKAN AND TARGET ggml-cpu)
    # With GGML_BACKEND_DL=ON, ggml-cpu is a MODULE rather than a transitive
    # dependency of ggml; vad.cpp still calls ggml_backend_cpu_* for its
    # "ggml-cpu" device entry, so link the module's import library explicitly.
    add_dependencies(vad ggml-cpu)
    target_link_libraries(vad PRIVATE "$<TARGET_LINKER_FILE:ggml-cpu>")
endif()

add_library(sortformer_helper_core STATIC
    src/protocol.cpp
    src/sortformer_engine.cpp
    ../common/vulkan_identity.cpp
)
target_include_directories(sortformer_helper_core PUBLIC src ../common)
if(SORTFORMER_HELPER_VULKAN)
    target_include_directories(sortformer_helper_core PRIVATE ${Vulkan_INCLUDE_DIR})
    target_compile_definitions(sortformer_helper_core PRIVATE PROTOTYPE_1_WITH_VULKAN=1)
    target_link_libraries(sortformer_helper_core PRIVATE gdi32)
endif()
target_link_libraries(sortformer_helper_core PUBLIC vad nlohmann_json::nlohmann_json)
if(MSVC)
    target_compile_options(sortformer_helper_core PRIVATE /W4 /permissive-)
else()
    target_compile_options(sortformer_helper_core PRIVATE -Wall -Wextra -Wpedantic)
endif()

add_executable(prototype-1-sortformer-helper src/main.cpp)
target_link_libraries(prototype-1-sortformer-helper PRIVATE sortformer_helper_core)
if(MSVC)
    target_compile_options(prototype-1-sortformer-helper PRIVATE /W4 /permissive-)
else()
    target_compile_options(prototype-1-sortformer-helper PRIVATE -Wall -Wextra -Wpedantic)
endif()

enable_testing()
add_executable(sortformer_protocol_tests tests/protocol_tests.cpp)
target_link_libraries(sortformer_protocol_tests PRIVATE sortformer_helper_core)
add_test(NAME sortformer_protocol_tests COMMAND sortformer_protocol_tests)
add_executable(vulkan_identity_tests ../common/vulkan_identity_tests.cpp)
target_link_libraries(vulkan_identity_tests PRIVATE sortformer_helper_core)
add_test(NAME vulkan_identity_tests COMMAND vulkan_identity_tests)
