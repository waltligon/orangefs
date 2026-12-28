# Windows client (WinFsp backend) - portable core and unit tests.
#
# The portable core (multi-mount configuration, mount table, path /
# NTSTATUS / FILETIME helpers) builds and is unit tested on Windows
# (MSVC) and on POSIX compilers. With -DOFS_WITH_WINFSP=ON on Windows
# the unit tests also check the WinFsp SDK structures and the Windows
# NTSTATUS / FILE_ATTRIBUTE values.
#
#   cmake -S src/client/windows/client-service -B build-winfsp \
#         -DOFS_WITH_WINFSP=ON -DWINFSP_ROOT="C:/Program Files (x86)/WinFsp"
#   cmake --build build-winfsp --config Release
#   ctest --test-dir build-winfsp -C Release --output-on-failure

cmake_minimum_required(VERSION 3.16)
project(orangefs_winfsp_client C)

option(OFS_WITH_WINFSP "Check WinFsp SDK structures in the unit tests" OFF)
option(OFS_WERROR "Treat warnings as errors in the WinFsp core and unit tests" ON)
option(OFS_BUILD_CLIENT "Build orangefs-client-winfsp.exe (libpvfs2, OpenSSL 3, WinFsp)" OFF)
set(WINFSP_ROOT "C:/Program Files (x86)/WinFsp" CACHE PATH "WinFsp install")

set(OFS_TOP ${CMAKE_CURRENT_SOURCE_DIR}/../../../..)

add_library(ofs_winfsp_core STATIC
    mount-config.c
    mount-table.c
    winfsp-util.c)
target_include_directories(ofs_winfsp_core PUBLIC
    ${CMAKE_CURRENT_SOURCE_DIR}
    ${OFS_TOP}/include)

if (WIN32)
    target_include_directories(ofs_winfsp_core PUBLIC
        ${OFS_TOP}/include/windows
        ${OFS_TOP}/src/common/windows)
    target_compile_definitions(ofs_winfsp_core PUBLIC
        WIN32 _CRT_SECURE_NO_WARNINGS _CRT_NONSTDC_NO_DEPRECATE)
endif()

if (MSVC)
    target_compile_options(ofs_winfsp_core PRIVATE /W4 /WX)
else()
    target_compile_options(ofs_winfsp_core PRIVATE -Wall -Wextra)
    if (OFS_WERROR)
        target_compile_options(ofs_winfsp_core PRIVATE -Werror)
    endif()
endif()

add_executable(test-winfsp-unit test-winfsp-unit.c)
target_link_libraries(test-winfsp-unit PRIVATE ofs_winfsp_core)
if (MSVC)
    target_compile_options(test-winfsp-unit PRIVATE /W4 /WX)
else()
    target_compile_options(test-winfsp-unit PRIVATE -Wall -Wextra)
    if (OFS_WERROR)
        target_compile_options(test-winfsp-unit PRIVATE -Werror)
    endif()
endif()

if (OFS_WITH_WINFSP)
    if (NOT EXISTS "${WINFSP_ROOT}/inc/winfsp/winfsp.h")
        message(FATAL_ERROR "WinFsp SDK headers not found under ${WINFSP_ROOT}/inc")
    endif()
    target_include_directories(test-winfsp-unit PRIVATE "${WINFSP_ROOT}/inc")
    target_compile_definitions(test-winfsp-unit PRIVATE OFS_TEST_WINFSP)
endif()

enable_testing()
add_test(NAME winfsp-unit COMMAND test-winfsp-unit)

if (OFS_BUILD_CLIENT)
    include(${CMAKE_CURRENT_SOURCE_DIR}/client.cmake)
endif()
