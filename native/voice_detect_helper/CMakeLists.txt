cmake_minimum_required(VERSION 3.24)
project(prototype_1_voice_detect_helper VERSION 0.1.0 LANGUAGES C CXX)

# Standalone voice-detect.cpp speaker-embedding helper for prototype-1.
# Builds the pinned voice-detect.cpp + ggml sources as a separate helper
# process (never linked into the Rust host) with CPU or loadable Vulkan ggml
# modules. No CUDA, ONNX, OpenMP, or Python runtime is used.
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
if(NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
    set(CMAKE_BUILD_TYPE Release CACHE STRING "" FORCE)
endif()

option(VOICE_DETECT_HELPER_VULKAN "Build the loadable ggml-vulkan backend" ON)

if(VOICE_DETECT_HELPER_VULKAN)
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

if(MSVC)
    set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded")
elseif(MINGW)
    # Statically link the MinGW C/C++ runtime so no libstdc++/libgcc/
    # libwinpthread DLLs need to ship beside the helper executable.
    set(CMAKE_EXE_LINKER_FLAGS "${CMAKE_EXE_LINKER_FLAGS} -static")
    set(CMAKE_SHARED_LINKER_FLAGS "${CMAKE_SHARED_LINKER_FLAGS} -static -static-libgcc -static-libstdc++")
    set(CMAKE_MODULE_LINKER_FLAGS "${CMAKE_MODULE_LINKER_FLAGS} -static -static-libgcc -static-libstdc++")
endif()

include(FetchContent)

FetchContent_Declare(voicedetect
    URL https://github.com/localai-org/voice-detect.cpp/archive/cf9e1d5641c710bf7d6fc9642f9b4cf7d2bde9b6.zip
    URL_HASH SHA256=deff2109c7724e973c378bae85df3880369536edf2e6f744e0c3dec3f0529beb
    DOWNLOAD_EXTRACT_TIMESTAMP FALSE
    SOURCE_SUBDIR cmake-do-not-add-subdirectory
)
FetchContent_MakeAvailable(voicedetect)

# Populate voice-detect.cpp's exact pinned ggml submodule revision.
FetchContent_Declare(ggml
    URL https://github.com/ggml-org/ggml/archive/707321c4cf6d21cb4bc831aa8b687dbf01a521ce.zip
    URL_HASH SHA256=a5ade34cfdc9efde04a846d30dae7352dea7d53df0816acc111a4f734d25d159
    DOWNLOAD_EXTRACT_TIMESTAMP FALSE
    SOURCE_DIR ${voicedetect_SOURCE_DIR}/third_party/ggml
    SOURCE_SUBDIR cmake-do-not-add-subdirectory
)
FetchContent_MakeAvailable(ggml)
add_subdirectory(${ggml_SOURCE_DIR} ${ggml_BINARY_DIR})

FetchContent_Declare(nlohmann_json
    URL https://github.com/nlohmann/json/archive/refs/tags/v3.12.0.zip
    URL_HASH SHA256=34660b5e9a407195d55e8da705ed26cc6d175ce5a6b1fb957e701fb4d5b04022
    DOWNLOAD_EXTRACT_TIMESTAMP FALSE
    SOURCE_SUBDIR cmake-do-not-add-subdirectory
)
FetchContent_MakeAvailable(nlohmann_json)
# Header-only usage without running nlohmann/json's own project configuration.
add_library(voice_detect_helper_json INTERFACE)
target_include_directories(voice_detect_helper_json SYSTEM INTERFACE ${nlohmann_json_SOURCE_DIR}/single_include)
add_library(nlohmann_json::nlohmann_json ALIAS voice_detect_helper_json)

# Apply the additive C-API lifecycle / PCI-selection patch idempotently with
# exact anchor checks (equivalent to patches/voicedetect-capi-lifecycle.patch).
set(VD_SRC "${voicedetect_SOURCE_DIR}")
include(${CMAKE_CURRENT_SOURCE_DIR}/cmake/apply-voicedetect-patch.cmake)

set(VOICEDETECT_BUILD_TESTS OFF CACHE BOOL "" FORCE)
set(VOICEDETECT_BUILD_CLI OFF CACHE BOOL "" FORCE)
# Build libvoicedetect itself statically; ggml stays shared/module when Vulkan
# is enabled so the CPU-only helper runs without ggml-vulkan.dll.
set(BUILD_SHARED_LIBS OFF CACHE BOOL "" FORCE)
add_subdirectory(${voicedetect_SOURCE_DIR} ${CMAKE_CURRENT_BINARY_DIR}/voicedetect)
if(VOICE_DETECT_HELPER_VULKAN AND TARGET ggml-cpu)
    # With GGML_BACKEND_DL=ON, ggml-cpu is a MODULE rather than a transitive
    # dependency of ggml; model_loader.cpp calls ggml_backend_cpu_buffer_from_ptr,
    # so link the module's import library explicitly.
    add_dependencies(voicedetect ggml-cpu)
    target_link_libraries(voicedetect PRIVATE "$<TARGET_LINKER_FILE:ggml-cpu>")
endif()

add_library(voice_detect_helper_core STATIC
    src/protocol.cpp
    src/voice_engine.cpp
    ../common/vulkan_identity.cpp
)
target_include_directories(voice_detect_helper_core PUBLIC src ../common)
if(VOICE_DETECT_HELPER_VULKAN)
    target_include_directories(voice_detect_helper_core PRIVATE ${Vulkan_INCLUDE_DIR})
    target_compile_definitions(voice_detect_helper_core PRIVATE PROTOTYPE_1_WITH_VULKAN=1)
    target_link_libraries(voice_detect_helper_core PRIVATE gdi32)
endif()
target_link_libraries(voice_detect_helper_core PUBLIC voicedetect nlohmann_json::nlohmann_json)
if(MSVC)
    target_compile_options(voice_detect_helper_core PRIVATE /W4 /permissive-)
else()
    target_compile_options(voice_detect_helper_core PRIVATE -Wall -Wextra -Wpedantic)
endif()

add_executable(prototype-1-voice-detect-helper src/main.cpp)
target_link_libraries(prototype-1-voice-detect-helper PRIVATE voice_detect_helper_core)
if(MSVC)
    target_compile_options(prototype-1-voice-detect-helper PRIVATE /W4 /permissive-)
else()
    target_compile_options(prototype-1-voice-detect-helper PRIVATE -Wall -Wextra -Wpedantic)
endif()

enable_testing()
add_executable(voice_detect_protocol_tests tests/protocol_tests.cpp)
target_link_libraries(voice_detect_protocol_tests PRIVATE voice_detect_helper_core)
add_test(NAME voice_detect_protocol_tests COMMAND voice_detect_protocol_tests)
add_executable(vulkan_identity_tests ../common/vulkan_identity_tests.cpp)
target_link_libraries(vulkan_identity_tests PRIVATE voice_detect_helper_core)
add_test(NAME vulkan_identity_tests COMMAND vulkan_identity_tests)
