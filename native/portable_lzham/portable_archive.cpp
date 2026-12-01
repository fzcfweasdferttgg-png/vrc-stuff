// Minimal deterministic portable-folder archive prototype using stable LZHAM.
// Format: fixed 128-byte header, SHA-256 manifest, one streamed LZHAM payload.
// This is a test format, not a production-compatible 7z/ZIP archive.
#include "lzham.h"

#include <windows.h>
#include <psapi.h>
#include <bcrypt.h>

#include <algorithm>
#include <cerrno>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <iomanip>
#include <iostream>
#include <limits>
#include <set>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

namespace {

typedef unsigned char Byte;
typedef std::vector<Byte> Bytes;
typedef std::vector<std::string> Strings;

const size_t IO_SIZE = 1024 * 1024;
const uint32_t HEADER_SIZE = 128;
const uint64_t MAX_MANIFEST_BYTES = 256ULL * 1024 * 1024;
const uint64_t MAX_ENTRY_COUNT = 1000000;
const uint64_t MAX_ARTIFACT_BYTES = 2ULL << 30;
const char HEADER_MAGIC[8] = { 'P', 'P', 'L', 'P', 'A', 'K', '0', '1' };
const char MANIFEST_MAGIC[8] = { 'P', 'P', 'L', 'M', 'A', 'N', '0', '1' };
const char LFS_POINTER_PREFIX[] = "version https://git-lfs.github.com/spec/v1";

struct Entry
{
    std::string path;
    uint64_t size;
    Bytes sha256;
    Entry() : size(0), sha256(32, 0) {}
};

struct Header
{
    uint32_t dict_log2;
    uint32_t table_rate;
    uint64_t manifest_size;
    uint64_t payload_size;
    uint64_t raw_size;
    uint64_t entry_count;
    Bytes manifest_sha256;
    Bytes payload_sha256;
    Header() : dict_log2(23), table_rate(0), manifest_size(0), payload_size(0), raw_size(0),
        entry_count(0), manifest_sha256(32, 0), payload_sha256(32, 0) {}
};

double wall_seconds()
{
    LARGE_INTEGER now, frequency;
    QueryPerformanceFrequency(&frequency);
    QueryPerformanceCounter(&now);
    return static_cast<double>(now.QuadPart) / static_cast<double>(frequency.QuadPart);
}

uint64_t peak_working_set()
{
    PROCESS_MEMORY_COUNTERS_EX counters;
    std::memset(&counters, 0, sizeof(counters));
    counters.cb = sizeof(counters);
    if (!GetProcessMemoryInfo(GetCurrentProcess(), reinterpret_cast<PPROCESS_MEMORY_COUNTERS>(&counters), sizeof(counters)))
        return 0;
    return static_cast<uint64_t>(counters.PeakWorkingSetSize);
}

std::string hex_digest(const Bytes &digest)
{
    static const char digits[] = "0123456789abcdef";
    std::string result;
    for (size_t i = 0; i != digest.size(); ++i)
    {
        result += digits[digest[i] >> 4];
        result += digits[digest[i] & 15];
    }
    return result;
}

std::wstring utf8_to_wide(const std::string &text)
{
    if (text.empty())
        return std::wstring();
    const int length = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text.data(), static_cast<int>(text.size()), NULL, 0);
    if (length <= 0)
        throw std::runtime_error("Invalid or overlong UTF-8 path");
    std::wstring result(static_cast<size_t>(length), L'\0');
    if (MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text.data(), static_cast<int>(text.size()), &result[0], length) != length)
        throw std::runtime_error("UTF-8 path conversion failed");
    return result;
}

std::wstring slashes_to_windows(std::wstring path)
{
    std::replace(path.begin(), path.end(), L'/', L'\\');
    return path;
}

std::string wide_to_utf8(const std::wstring &text)
{
    if (text.empty())
        return std::string();
    const int length = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, text.data(), static_cast<int>(text.size()), NULL, 0, NULL, NULL);
    if (length <= 0)
        throw std::runtime_error("Invalid or overlong UTF-16 command-line argument");
    std::string result(static_cast<size_t>(length), '\0');
    if (WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, text.data(), static_cast<int>(text.size()), &result[0], length, NULL, NULL) != length)
        throw std::runtime_error("UTF-16 command-line conversion failed");
    return result;
}

std::wstring long_path(std::wstring path)
{
    path = slashes_to_windows(path);
    if (path.compare(0, 4, L"\\\\?\\") == 0)
        return path;
    if (path.compare(0, 2, L"\\\\") == 0)
        return L"\\\\?\\UNC\\" + path.substr(2);
    return L"\\\\?\\" + path;
}

std::wstring absolute_path(const std::string &path)
{
    const std::wstring input = slashes_to_windows(utf8_to_wide(path));
    const DWORD needed = GetFullPathNameW(input.c_str(), 0, NULL, NULL);
    if (!needed)
        throw std::runtime_error("Cannot resolve absolute output path");
    std::wstring result(static_cast<size_t>(needed), L'\0');
    if (!GetFullPathNameW(input.c_str(), needed, &result[0], NULL))
        throw std::runtime_error("Cannot resolve absolute output path");
    if (!result.empty() && result[result.size() - 1] == L'\0')
        result.resize(result.size() - 1);
    return result;
}

bool exists(const std::wstring &path)
{
    return GetFileAttributesW(long_path(path).c_str()) != INVALID_FILE_ATTRIBUTES;
}

void append_u32(Bytes &out, uint32_t value)
{
    for (unsigned int i = 0; i != 4; ++i)
        out.push_back(static_cast<Byte>((value >> (i * 8)) & 0xFF));
}

void append_u64(Bytes &out, uint64_t value)
{
    for (unsigned int i = 0; i != 8; ++i)
        out.push_back(static_cast<Byte>((value >> (i * 8)) & 0xFF));
}

bool get_u32(const Bytes &in, size_t &pos, uint32_t &value)
{
    if (pos > in.size() || in.size() - pos < 4)
        return false;
    value = 0;
    for (unsigned int i = 0; i != 4; ++i)
        value |= static_cast<uint32_t>(in[pos++]) << (i * 8);
    return true;
}

bool get_u64(const Bytes &in, size_t &pos, uint64_t &value)
{
    if (pos > in.size() || in.size() - pos < 8)
        return false;
    value = 0;
    for (unsigned int i = 0; i != 8; ++i)
        value |= static_cast<uint64_t>(in[pos++]) << (i * 8);
    return true;
}

class Sha256
{
    BCRYPT_HASH_HANDLE hash_;
    Bytes object_;
    Bytes result_;
    bool finished_;
    static BCRYPT_ALG_HANDLE provider()
    {
        static BCRYPT_ALG_HANDLE algorithm = NULL;
        if (!algorithm && BCryptOpenAlgorithmProvider(&algorithm, BCRYPT_SHA256_ALGORITHM, NULL, 0) < 0)
            throw std::runtime_error("BCrypt SHA-256 provider initialization failed");
        return algorithm;
    }
public:
    Sha256() : hash_(NULL), result_(32, 0), finished_(false)
    {
        reset();
    }
    ~Sha256()
    {
        if (hash_)
            BCryptDestroyHash(hash_);
    }
    void reset()
    {
        if (hash_)
        {
            BCryptDestroyHash(hash_);
            hash_ = NULL;
        }
        std::fill(result_.begin(), result_.end(), 0);
        finished_ = false;
        DWORD object_size = 0, copied = 0;
        if (BCryptGetProperty(provider(), BCRYPT_OBJECT_LENGTH, reinterpret_cast<PUCHAR>(&object_size), sizeof(object_size), &copied, 0) < 0 || !object_size)
            throw std::runtime_error("Cannot query SHA-256 object size");
        object_.resize(object_size);
        if (BCryptCreateHash(provider(), &hash_, &object_[0], object_size, NULL, 0, 0) < 0)
            throw std::runtime_error("Cannot create SHA-256 hash");
    }
    void update(const void *data, size_t size)
    {
        if (finished_)
            throw std::runtime_error("SHA-256 hash already finalized");
        const Byte *bytes = static_cast<const Byte *>(data);
        while (size)
        {
            const ULONG chunk = static_cast<ULONG>(std::min<size_t>(size, 0x7FFFFFFF));
            if (BCryptHashData(hash_, const_cast<PUCHAR>(bytes), chunk, 0) < 0)
                throw std::runtime_error("SHA-256 update failed");
            bytes += chunk;
            size -= chunk;
        }
    }
    const Bytes &finish()
    {
        if (!finished_)
        {
            if (BCryptFinishHash(hash_, &result_[0], static_cast<ULONG>(result_.size()), 0) < 0)
                throw std::runtime_error("SHA-256 finalization failed");
            finished_ = true;
        }
        return result_;
    }
private:
    Sha256(const Sha256 &);
    Sha256 &operator=(const Sha256 &);
};

class FileReader
{
    HANDLE handle_;
public:
    FileReader() : handle_(INVALID_HANDLE_VALUE) {}
    ~FileReader() { close(); }
    void open(const std::wstring &path)
    {
        close();
        handle_ = CreateFileW(long_path(path).c_str(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN, NULL);
        if (handle_ == INVALID_HANDLE_VALUE)
            throw std::runtime_error("Cannot open input file");
    }
    size_t read(void *buffer, size_t size)
    {
        DWORD done = 0;
        const DWORD request = static_cast<DWORD>(std::min<size_t>(size, 0x7FFFFFFF));
        if (!ReadFile(handle_, buffer, request, &done, NULL))
            throw std::runtime_error("Input file read failed");
        return static_cast<size_t>(done);
    }
    uint64_t size() const
    {
        LARGE_INTEGER value;
        if (!GetFileSizeEx(handle_, &value) || value.QuadPart < 0)
            throw std::runtime_error("Cannot determine input file size");
        return static_cast<uint64_t>(value.QuadPart);
    }
    void close()
    {
        if (handle_ != INVALID_HANDLE_VALUE)
        {
            CloseHandle(handle_);
            handle_ = INVALID_HANDLE_VALUE;
        }
    }
private:
    FileReader(const FileReader &);
    FileReader &operator=(const FileReader &);
};

class FileWriter
{
    HANDLE handle_;
public:
    FileWriter() : handle_(INVALID_HANDLE_VALUE) {}
    ~FileWriter() { if (handle_ != INVALID_HANDLE_VALUE) CloseHandle(handle_); }
    bool is_open() const { return handle_ != INVALID_HANDLE_VALUE; }
    void open_new(const std::wstring &path)
    {
        close();
        handle_ = CreateFileW(long_path(path).c_str(), GENERIC_WRITE, 0, NULL, CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN, NULL);
        if (handle_ == INVALID_HANDLE_VALUE)
            throw std::runtime_error("Cannot create new output file");
    }
    void write(const void *buffer, size_t size)
    {
        const Byte *bytes = static_cast<const Byte *>(buffer);
        while (size)
        {
            DWORD done = 0;
            const DWORD request = static_cast<DWORD>(std::min<size_t>(size, 0x7FFFFFFF));
            if (!WriteFile(handle_, bytes, request, &done, NULL) || done != request)
                throw std::runtime_error("Output file write failed");
            bytes += done;
            size -= done;
        }
    }
    void close()
    {
        if (handle_ != INVALID_HANDLE_VALUE)
        {
            if (!CloseHandle(handle_))
            {
                handle_ = INVALID_HANDLE_VALUE;
                throw std::runtime_error("Output file close failed");
            }
            handle_ = INVALID_HANDLE_VALUE;
        }
    }
    void flush()
    {
        if (handle_ == INVALID_HANDLE_VALUE || !FlushFileBuffers(handle_))
            throw std::runtime_error("Output file flush failed");
    }
private:
    FileWriter(const FileWriter &);
    FileWriter &operator=(const FileWriter &);
};

bool python_transient_path(const std::string &path)
{
    std::string lower = path;
    for (size_t i = 0; i != lower.size(); ++i)
        if (lower[i] >= 'A' && lower[i] <= 'Z')
            lower[i] = static_cast<char>(lower[i] - 'A' + 'a');
    const std::string cache = "__pycache__";
    if (lower == cache || lower.compare(0, cache.size() + 1, cache + "/") == 0 ||
        lower.find("/" + cache + "/") != std::string::npos ||
        (lower.size() > cache.size() && lower.compare(lower.size() - cache.size() - 1, cache.size() + 1, "/" + cache) == 0))
        return true;
    return (lower.size() >= 4 && lower.compare(lower.size() - 4, 4, ".pyc") == 0) ||
        (lower.size() >= 4 && lower.compare(lower.size() - 4, 4, ".pyo") == 0);
}

bool excluded_path(const std::string &path)
{
    std::string lower = path;
    for (size_t i = 0; i != lower.size(); ++i)
        if (lower[i] >= 'A' && lower[i] <= 'Z')
            lower[i] = static_cast<char>(lower[i] - 'A' + 'a');
    return lower == ".git" || lower.compare(0, 5, ".git/") == 0 ||
        lower == "var/data_user" || lower.compare(0, 14, "var/data_user/") == 0 ||
        lower == "var/cache" || lower.compare(0, 10, "var/cache/") == 0 ||
        lower == "runtime/.venv" || lower.compare(0, 14, "runtime/.venv/") == 0 ||
        python_transient_path(lower);
}

bool reserved_component(const std::wstring &component)
{
    const size_t dot = component.find(L'.');
    std::wstring base = component.substr(0, dot);
    if (base.empty())
        return false;
    CharUpperBuffW(&base[0], static_cast<DWORD>(base.size()));
    if (base == L"CON" || base == L"PRN" || base == L"AUX" || base == L"NUL" ||
        base == L"CONIN$" || base == L"CONOUT$")
        return true;
    if (base.size() == 4 && (base.compare(0, 3, L"COM") == 0 || base.compare(0, 3, L"LPT") == 0))
    {
        if (base[3] >= L'0' && base[3] <= L'9')
            return true;
        if (base[3] == L'¹' || base[3] == L'²' || base[3] == L'³')
            return true;
    }
    return false;
}

std::wstring case_fold_path(const std::string &path)
{
    std::wstring result = slashes_to_windows(utf8_to_wide(path));
    if (!result.empty())
        CharLowerBuffW(&result[0], static_cast<DWORD>(result.size()));
    return result;
}

std::string normalize_relative(const std::string &input)
{
    std::string path = input;
    std::replace(path.begin(), path.end(), '\\', '/');
    if (path.empty() || path[0] == '/' || path.find(':') != std::string::npos || path[path.size() - 1] == '/')
        throw std::runtime_error("Unsafe absolute, drive-qualified, empty, or directory path");
    const std::wstring wide = utf8_to_wide(path);
    size_t start = 0;
    while (start <= path.size())
    {
        const size_t slash = path.find('/', start);
        const size_t end = slash == std::string::npos ? path.size() : slash;
        const std::string part = path.substr(start, end - start);
        if (part.empty() || part == "." || part == "..")
            throw std::runtime_error("Non-canonical or traversal path component");
        const std::wstring wide_part = utf8_to_wide(part);
        if (wide_part.empty() || wide_part[wide_part.size() - 1] == L' ' || wide_part[wide_part.size() - 1] == L'.' || reserved_component(wide_part))
            throw std::runtime_error("Windows-reserved or non-canonical path component");
        for (size_t i = 0; i != wide_part.size(); ++i)
        {
            const wchar_t c = wide_part[i];
            if (c < 32 || c == L'<' || c == L'>' || c == L':' || c == L'"' || c == L'|' || c == L'?' || c == L'*')
                throw std::runtime_error("Invalid Windows path character");
        }
        if (slash == std::string::npos)
            break;
        start = slash + 1;
    }
    return path;
}

bool entry_path_less(const Entry &a, const Entry &b)
{
    return a.path < b.path;
}

void validate_entries(std::vector<Entry> &entries)
{
    std::sort(entries.begin(), entries.end(), entry_path_less);
    std::set<std::wstring> files, directories;
    for (size_t i = 0; i != entries.size(); ++i)
    {
        entries[i].path = normalize_relative(entries[i].path);
        if (entries[i].path.size() > 32767)
            throw std::runtime_error("Relative path is too long");
        const std::wstring full = case_fold_path(entries[i].path);
        if (files.count(full) || directories.count(full))
            throw std::runtime_error("Duplicate or case-insensitive file/directory collision: " + entries[i].path);
        const size_t length = full.size();
        for (size_t pos = 0; pos < length; ++pos)
        {
            if (full[pos] == L'\\')
            {
                const std::wstring parent = full.substr(0, pos);
                if (files.count(parent))
                    throw std::runtime_error("Parent path is also a file: " + entries[i].path);
                directories.insert(parent);
            }
        }
        files.insert(full);
    }
}

Strings read_file_list(const std::string &path)
{
    std::ifstream in(path.c_str(), std::ios::binary | std::ios::ate);
    if (!in)
        throw std::runtime_error("Cannot open git ls-files list");
    const std::ifstream::pos_type end = in.tellg();
    if (end < 0)
        throw std::runtime_error("Cannot size git ls-files list");
    Bytes bytes(static_cast<size_t>(end));
    in.seekg(0, std::ios::beg);
    if (!bytes.empty())
        in.read(reinterpret_cast<char *>(&bytes[0]), bytes.size());
    if (!in.good() && !in.eof())
        throw std::runtime_error("Cannot read git ls-files list");
    Strings result;
    size_t start = 0;
    for (size_t i = 0; i <= bytes.size(); ++i)
    {
        if (i == bytes.size() || bytes[i] == 0)
        {
            if (i != start)
                result.push_back(std::string(reinterpret_cast<const char *>(&bytes[start]), i - start));
            start = i + 1;
        }
    }
    return result;
}

std::wstring source_file_path(const std::wstring &root, const std::string &relative)
{
    return root + L"\\" + slashes_to_windows(utf8_to_wide(relative));
}

void hash_source_file(const std::wstring &root, Entry &entry)
{
    const std::wstring path = source_file_path(root, entry.path);
    const DWORD attributes = GetFileAttributesW(long_path(path).c_str());
    if (attributes == INVALID_FILE_ATTRIBUTES || (attributes & FILE_ATTRIBUTE_DIRECTORY) || (attributes & FILE_ATTRIBUTE_REPARSE_POINT))
        throw std::runtime_error("Selected source is missing, non-file, or a reparse point: " + entry.path);
    FileReader reader;
    reader.open(path);
    Sha256 sha;
    Bytes buffer(IO_SIZE);
    uint64_t total = 0;
    bool first = true;
    for (;;)
    {
        const size_t got = reader.read(&buffer[0], buffer.size());
        if (!got)
            break;
        if (first && got >= sizeof(LFS_POINTER_PREFIX) - 1 &&
            std::memcmp(&buffer[0], LFS_POINTER_PREFIX, sizeof(LFS_POINTER_PREFIX) - 1) == 0)
            throw std::runtime_error("Git LFS pointer encountered instead of real payload: " + entry.path);
        first = false;
        sha.update(&buffer[0], got);
        total += got;
    }
    reader.close();
    entry.size = total;
    entry.sha256 = sha.finish();
}

Bytes make_manifest(const std::vector<Entry> &entries)
{
    Bytes manifest(MANIFEST_MAGIC, MANIFEST_MAGIC + 8);
    for (size_t i = 0; i != entries.size(); ++i)
    {
        append_u32(manifest, static_cast<uint32_t>(entries[i].path.size()));
        append_u32(manifest, 0);
        append_u64(manifest, entries[i].size);
        manifest.insert(manifest.end(), entries[i].sha256.begin(), entries[i].sha256.end());
        manifest.insert(manifest.end(), entries[i].path.begin(), entries[i].path.end());
    }
    return manifest;
}

Bytes serialize_header(const Header &header)
{
    Bytes out(HEADER_MAGIC, HEADER_MAGIC + 8);
    append_u32(out, HEADER_SIZE);
    append_u32(out, 1);
    append_u32(out, header.dict_log2);
    append_u32(out, header.table_rate);
    append_u32(out, 0);
    append_u32(out, 0);
    append_u64(out, header.manifest_size);
    append_u64(out, header.payload_size);
    append_u64(out, header.raw_size);
    append_u64(out, header.entry_count);
    out.insert(out.end(), header.manifest_sha256.begin(), header.manifest_sha256.end());
    out.insert(out.end(), header.payload_sha256.begin(), header.payload_sha256.end());
    if (out.size() != HEADER_SIZE)
        throw std::runtime_error("Internal header size error");
    return out;
}

uint64_t checked_artifact_size(const Header &header)
{
    if (header.manifest_size > std::numeric_limits<uint64_t>::max() - HEADER_SIZE)
        throw std::runtime_error("Artifact size arithmetic overflow");
    const uint64_t prefix_size = HEADER_SIZE + header.manifest_size;
    if (header.payload_size > std::numeric_limits<uint64_t>::max() - prefix_size)
        throw std::runtime_error("Artifact size arithmetic overflow");
    const uint64_t total = prefix_size + header.payload_size;
    if (total >= MAX_ARTIFACT_BYTES)
        throw std::runtime_error("Artifact is not below 2 GiB");
    return total;
}

Header parse_header(const Bytes &bytes, uint64_t artifact_size)
{
    if (bytes.size() != HEADER_SIZE || !std::equal(HEADER_MAGIC, HEADER_MAGIC + 8, bytes.begin()))
        throw std::runtime_error("Bad archive magic or header size");
    size_t pos = 8;
    uint32_t header_size, version, dict, table, flags, reserved;
    uint64_t manifest_size, payload_size, raw_size, count;
    if (!get_u32(bytes, pos, header_size) || !get_u32(bytes, pos, version) || !get_u32(bytes, pos, dict) ||
        !get_u32(bytes, pos, table) || !get_u32(bytes, pos, flags) || !get_u32(bytes, pos, reserved) ||
        !get_u64(bytes, pos, manifest_size) || !get_u64(bytes, pos, payload_size) ||
        !get_u64(bytes, pos, raw_size) || !get_u64(bytes, pos, count) || pos != 64)
        throw std::runtime_error("Truncated archive header");
    Header header;
    header.dict_log2 = dict;
    header.table_rate = table;
    header.manifest_size = manifest_size;
    header.payload_size = payload_size;
    header.raw_size = raw_size;
    header.entry_count = count;
    header.manifest_sha256.assign(bytes.begin() + 64, bytes.begin() + 96);
    header.payload_sha256.assign(bytes.begin() + 96, bytes.begin() + 128);
    if (header_size != HEADER_SIZE || version != 1 || flags || reserved || dict < LZHAM_MIN_DICT_SIZE_LOG2 ||
        dict > LZHAM_MAX_DICT_SIZE_LOG2_X64 || manifest_size < 8 || manifest_size > MAX_MANIFEST_BYTES ||
        count > MAX_ENTRY_COUNT || manifest_size > artifact_size - HEADER_SIZE ||
        payload_size != artifact_size - HEADER_SIZE - manifest_size)
        throw std::runtime_error("Invalid archive bounds, version, flags, or codec parameters");
    return header;
}

void write_stream(std::ofstream &out, const void *data, size_t size)
{
    if (size)
        out.write(static_cast<const char *>(data), static_cast<std::streamsize>(size));
    if (!out)
        throw std::runtime_error("Artifact write failed");
}

void write_stream(std::ofstream &out, const Bytes &data)
{
    write_stream(out, data.empty() ? NULL : &data[0], data.size());
}

void read_stream(std::ifstream &in, void *data, size_t size)
{
    if (size)
        in.read(static_cast<char *>(data), static_cast<std::streamsize>(size));
    if (!in || static_cast<size_t>(in.gcount()) != size)
        throw std::runtime_error("Artifact read failed or truncated input");
}

std::vector<Entry> parse_manifest(const Bytes &manifest, const Header &header)
{
    if (manifest.size() < 8 || !std::equal(MANIFEST_MAGIC, MANIFEST_MAGIC + 8, manifest.begin()))
        throw std::runtime_error("Bad manifest magic");
    Sha256 sha;
    sha.update(&manifest[0], manifest.size());
    if (sha.finish() != header.manifest_sha256)
        throw std::runtime_error("Manifest SHA-256 mismatch");
    std::vector<Entry> entries;
    entries.reserve(static_cast<size_t>(header.entry_count));
    size_t pos = 8;
    uint64_t raw_sum = 0;
    for (uint64_t i = 0; i != header.entry_count; ++i)
    {
        uint32_t path_size, reserved;
        uint64_t file_size;
        if (!get_u32(manifest, pos, path_size) || !get_u32(manifest, pos, reserved) || !get_u64(manifest, pos, file_size) ||
            reserved || !path_size || path_size > 32767 || pos > manifest.size() || manifest.size() - pos < 32 + path_size)
            throw std::runtime_error("Invalid or truncated manifest entry");
        Entry entry;
        entry.size = file_size;
        entry.sha256.assign(manifest.begin() + pos, manifest.begin() + pos + 32);
        pos += 32;
        entry.path.assign(reinterpret_cast<const char *>(&manifest[pos]), path_size);
        pos += path_size;
        if (normalize_relative(entry.path) != entry.path)
            throw std::runtime_error("Manifest path is not in canonical form");
        if (raw_sum > std::numeric_limits<uint64_t>::max() - file_size)
            throw std::runtime_error("Uncompressed size overflow");
        raw_sum += file_size;
        if (entries.size() && entries.back().path >= entry.path)
            throw std::runtime_error("Manifest paths are not strictly sorted");
        entries.push_back(entry);
    }
    if (pos != manifest.size() || raw_sum != header.raw_size)
        throw std::runtime_error("Manifest length or total raw size mismatch");
    validate_entries(entries);
    return entries;
}

void compress_input(lzham_compress_state_ptr state, const Byte *data, size_t size, bool final,
    std::ofstream &artifact, Sha256 &payload_sha, uint64_t &payload_size)
{
    Bytes output(IO_SIZE);
    size_t offset = 0;
    for (;;)
    {
        size_t input_size = size - offset;
        size_t output_size = output.size();
        const lzham_compress_status_t status = lzham_compress(state, data ? data + offset : NULL,
            &input_size, &output[0], &output_size, final);
        if (input_size > size - offset)
            throw std::runtime_error("Compressor consumed an invalid byte count");
        offset += input_size;
        if (output_size)
        {
            write_stream(artifact, &output[0], output_size);
            payload_sha.update(&output[0], output_size);
            if (payload_size > std::numeric_limits<uint64_t>::max() - output_size)
                throw std::runtime_error("Compressed payload size arithmetic overflow");
            payload_size += output_size;
        }
        if (status >= LZHAM_COMP_STATUS_FIRST_FAILURE_CODE)
            throw std::runtime_error("LZHAM streaming compression failed");
        if (status == LZHAM_COMP_STATUS_SUCCESS)
        {
            if (!final || offset != size)
                throw std::runtime_error("Unexpected early LZHAM compression completion");
            return;
        }
        if (!final && offset == size && output_size < output.size())
            return;
        if (!input_size && !output_size)
            throw std::runtime_error("LZHAM compressor made no progress");
    }
}

int pack(const std::string &root_text, const std::string &list_path, const std::string &artifact_path,
    const std::string &raw_corpus_path)
{
    const double started = wall_seconds();
    const std::wstring root = absolute_path(root_text);
    const std::wstring artifact_wide = absolute_path(artifact_path);
    if (exists(artifact_wide))
        throw std::runtime_error("Pack artifact already exists; refusing to overwrite");
    const Strings list = read_file_list(list_path);
    std::vector<Entry> entries;
    size_t excluded = 0;
    for (size_t i = 0; i != list.size(); ++i)
    {
        Entry entry;
        entry.path = normalize_relative(list[i]);
        if (excluded_path(entry.path))
        {
            ++excluded;
            continue;
        }
        entries.push_back(entry);
    }
    if (entries.size() > MAX_ENTRY_COUNT)
        throw std::runtime_error("File count exceeds 1,000,000-entry limit");
    validate_entries(entries);

    uint64_t expected_manifest_size = 8;
    for (size_t i = 0; i != entries.size(); ++i)
    {
        const uint64_t record_size = 48 + entries[i].path.size();
        if (record_size > MAX_MANIFEST_BYTES || expected_manifest_size > MAX_MANIFEST_BYTES - record_size)
            throw std::runtime_error("Manifest exceeds 256 MiB limit");
        expected_manifest_size += record_size;
    }

    uint64_t raw_size = 0;
    for (size_t i = 0; i != entries.size(); ++i)
    {
        hash_source_file(root, entries[i]);
        if (raw_size > std::numeric_limits<uint64_t>::max() - entries[i].size)
            throw std::runtime_error("Total source size overflow");
        raw_size += entries[i].size;
    }

    Header header;
    header.entry_count = entries.size();
    header.raw_size = raw_size;
    const Bytes manifest = make_manifest(entries);
    if (manifest.size() != expected_manifest_size)
        throw std::runtime_error("Internal manifest size mismatch");
    header.manifest_size = manifest.size();
    Sha256 manifest_sha;
    manifest_sha.update(&manifest[0], manifest.size());
    header.manifest_sha256 = manifest_sha.finish();

    char suffix[64];
    sprintf_s(suffix, sizeof(suffix), ".tmp-%lu-%lu", static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
    const std::string temporary_path = artifact_path + suffix;
    const std::wstring temporary_wide = absolute_path(temporary_path);
    if (exists(temporary_wide))
        throw std::runtime_error("Temporary pack artifact collision");

    try
    {
        std::ofstream artifact(temporary_path.c_str(), std::ios::binary | std::ios::out | std::ios::trunc);
        if (!artifact)
            throw std::runtime_error("Cannot create temporary pack artifact");
        write_stream(artifact, serialize_header(header));
        write_stream(artifact, &manifest[0], manifest.size());

        lzham_compress_params params;
        std::memset(&params, 0, sizeof(params));
        params.m_struct_size = sizeof(params);
        params.m_dict_size_log2 = header.dict_log2;
        params.m_level = LZHAM_COMP_LEVEL_DEFAULT;
        params.m_max_helper_threads = 0;
        params.m_compress_flags = LZHAM_COMP_FLAG_DETERMINISTIC_PARSING;
        lzham_compress_state_ptr state = lzham_compress_init(&params);
        if (!state)
            throw std::runtime_error("LZHAM compressor initialization failed");

        Sha256 payload_sha;
        FileWriter raw_writer;
        if (!raw_corpus_path.empty())
            raw_writer.open_new(absolute_path(raw_corpus_path));
        Bytes input(IO_SIZE);
        try
        {
            for (size_t i = 0; i != entries.size(); ++i)
            {
                FileReader reader;
                reader.open(source_file_path(root, entries[i].path));
                Sha256 second_sha;
                uint64_t file_total = 0;
                for (;;)
                {
                    const size_t got = reader.read(&input[0], input.size());
                    if (!got)
                        break;
                    second_sha.update(&input[0], got);
                    file_total += got;
                    if (!raw_corpus_path.empty())
                        raw_writer.write(&input[0], got);
                    compress_input(state, &input[0], got, false, artifact, payload_sha, header.payload_size);
                }
                reader.close();
                if (file_total != entries[i].size || second_sha.finish() != entries[i].sha256)
                    throw std::runtime_error("Source changed between hashing and compression: " + entries[i].path);
            }
            compress_input(state, NULL, 0, true, artifact, payload_sha, header.payload_size);
        }
        catch (...)
        {
            lzham_compress_deinit(state);
            throw;
        }
        lzham_compress_deinit(state);
        if (!raw_corpus_path.empty())
            raw_writer.close();
        header.payload_sha256 = payload_sha.finish();
        artifact.seekp(0, std::ios::beg);
        write_stream(artifact, serialize_header(header));
        artifact.flush();
        if (!artifact)
            throw std::runtime_error("Cannot finalize pack artifact");
        artifact.close();
        if (artifact.fail())
            throw std::runtime_error("Cannot close pack artifact");
        (void)checked_artifact_size(header);
        if (!MoveFileW(long_path(temporary_wide).c_str(), long_path(artifact_wide).c_str()))
            throw std::runtime_error("Cannot atomically publish pack artifact");
    }
    catch (...)
    {
        DeleteFileW(long_path(temporary_wide).c_str());
        throw;
    }

    std::cout << std::fixed << std::setprecision(6)
        << "mode=pack\nformat=PPLPAK01\nselected_files=" << entries.size()
        << "\nexcluded_tracked_entries=" << excluded
        << "\nraw_file_bytes=" << raw_size
        << "\nmanifest_bytes=" << header.manifest_size
        << "\nlzham_payload_bytes=" << header.payload_size
        << "\nartifact_bytes=" << (header.payload_size + HEADER_SIZE + header.manifest_size)
        << "\nunder_2_gib=PASS"
        << "\nmanifest_sha256=" << hex_digest(header.manifest_sha256)
        << "\npayload_sha256=" << hex_digest(header.payload_sha256)
        << "\nwall_seconds=" << (wall_seconds() - started)
        << "\npeak_working_set_bytes=" << peak_working_set()
        << "\nartifact=" << artifact_path << "\n";
    return 0;
}

void remove_tree(const std::wstring &path)
{
    WIN32_FIND_DATAW data;
    HANDLE find = FindFirstFileW(long_path(path + L"\\*").c_str(), &data);
    if (find != INVALID_HANDLE_VALUE)
    {
        do
        {
            if (!std::wcscmp(data.cFileName, L".") || !std::wcscmp(data.cFileName, L".."))
                continue;
            const std::wstring child = path + L"\\" + data.cFileName;
            if (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)
                remove_tree(child);
            else
                DeleteFileW(long_path(child).c_str());
        } while (FindNextFileW(find, &data));
        FindClose(find);
    }
    RemoveDirectoryW(long_path(path).c_str());
}

std::wstring prepare_output_file(const std::wstring &temporary_root, const std::string &relative)
{
    const std::wstring relative_wide = slashes_to_windows(utf8_to_wide(relative));
    const std::wstring full = temporary_root + L"\\" + relative_wide;
    for (size_t pos = temporary_root.size() + 1; pos < full.size(); ++pos)
    {
        if (full[pos] == L'\\')
        {
            const std::wstring directory = full.substr(0, pos);
            if (!CreateDirectoryW(long_path(directory).c_str(), NULL) && GetLastError() != ERROR_ALREADY_EXISTS)
                throw std::runtime_error("Cannot create extraction directory");
        }
    }
    return full;
}

class ExtractionSink
{
    const std::vector<Entry> &entries_;
    std::wstring root_;
    size_t index_;
    uint64_t remaining_;
    FileWriter writer_;
    Sha256 file_sha_;
public:
    ExtractionSink(const std::vector<Entry> &entries, const std::wstring &root)
        : entries_(entries), root_(root), index_(0), remaining_(0) {}
    void prepare()
    {
        while (index_ < entries_.size() && !writer_.is_open())
        {
            writer_.open_new(prepare_output_file(root_, entries_[index_].path));
            remaining_ = entries_[index_].size;
            if (!remaining_)
                finish_file();
        }
    }
    void write(const Byte *data, size_t size)
    {
        while (size)
        {
            prepare();
            if (index_ == entries_.size())
                throw std::runtime_error("Decompressed data exceeds manifest");
            const size_t chunk = static_cast<size_t>(std::min<uint64_t>(size, remaining_));
            writer_.write(data, chunk);
            file_sha_.update(data, chunk);
            data += chunk;
            size -= chunk;
            remaining_ -= chunk;
            if (!remaining_)
                finish_file();
        }
    }
    void finish_file()
    {
        writer_.close();
        if (file_sha_.finish() != entries_[index_].sha256)
            throw std::runtime_error("File SHA-256 mismatch: " + entries_[index_].path);
        ++index_;
        remaining_ = 0;
        file_sha_.reset();
    }
    bool complete() const { return index_ == entries_.size(); }
private:
    ExtractionSink(const ExtractionSink &);
    ExtractionSink &operator=(const ExtractionSink &);
};

void compare_source_files(const std::wstring &source_root, const std::wstring &temporary_root,
    const std::vector<Entry> &entries, uint64_t &compared_bytes)
{
    Bytes a(IO_SIZE), b(IO_SIZE);
    for (size_t i = 0; i != entries.size(); ++i)
    {
        FileReader source, extracted;
        source.open(source_file_path(source_root, entries[i].path));
        extracted.open(source_file_path(temporary_root, entries[i].path));
        uint64_t total = 0;
        for (;;)
        {
            const size_t a_size = source.read(&a[0], a.size());
            const size_t b_size = extracted.read(&b[0], b.size());
            if (a_size != b_size || (a_size && std::memcmp(&a[0], &b[0], a_size) != 0))
                throw std::runtime_error("Direct byte comparison failed: " + entries[i].path);
            total += a_size;
            if (!a_size)
                break;
        }
        if (total != entries[i].size)
            throw std::runtime_error("Compared file size differs from manifest: " + entries[i].path);
        compared_bytes += total;
    }
}

int unpack(const std::string &artifact_path, const std::string &output_path, const std::string &source_path)
{
    const double started = wall_seconds();
    std::ifstream artifact(artifact_path.c_str(), std::ios::binary | std::ios::ate);
    if (!artifact)
        throw std::runtime_error("Cannot open archive");
    const std::ifstream::pos_type end = artifact.tellg();
    if (end < HEADER_SIZE)
        throw std::runtime_error("Archive is too small");
    const uint64_t artifact_size = static_cast<uint64_t>(end);
    artifact.seekg(0, std::ios::beg);
    Bytes header_bytes(HEADER_SIZE);
    read_stream(artifact, &header_bytes[0], header_bytes.size());
    const Header header = parse_header(header_bytes, artifact_size);
    Bytes manifest(static_cast<size_t>(header.manifest_size));
    read_stream(artifact, &manifest[0], manifest.size());
    const std::vector<Entry> entries = parse_manifest(manifest, header);

    const std::wstring output = absolute_path(output_path);
    if (exists(output))
        throw std::runtime_error("Extraction destination already exists; a new path is required");
    wchar_t suffix[128];
    swprintf(suffix, sizeof(suffix) / sizeof(suffix[0]), L".tmp-%lu-%lu",
        static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
    const size_t slash = output.find_last_of(L'\\');
    if (slash == std::wstring::npos || slash < 2)
        throw std::runtime_error("Invalid extraction destination");
    const std::wstring temporary = output.substr(0, slash + 1) + L"." + output.substr(slash + 1) + suffix;
    if (exists(temporary) || !CreateDirectoryW(long_path(temporary).c_str(), NULL))
        throw std::runtime_error("Cannot create new temporary extraction directory");

    try
    {
        lzham_decompress_params params;
        std::memset(&params, 0, sizeof(params));
        params.m_struct_size = sizeof(params);
        params.m_dict_size_log2 = header.dict_log2;
        params.m_table_update_rate = header.table_rate;
        params.m_decompress_flags = LZHAM_DECOMP_FLAG_COMPUTE_ADLER32;
        lzham_decompress_state_ptr state = lzham_decompress_init(&params);
        if (!state)
            throw std::runtime_error("LZHAM decompressor initialization failed");

        Sha256 payload_sha;
        Bytes input(IO_SIZE), output_buffer(IO_SIZE);
        size_t input_pos = 0, input_size = 0;
        uint64_t payload_remaining = header.payload_size;
        uint64_t raw_remaining = header.raw_size;
        bool success = false;
        ExtractionSink sink(entries, temporary);
        try
        {
            for (;;)
            {
                sink.prepare();
                if (input_pos == input_size && payload_remaining)
                {
                    input_size = static_cast<size_t>(std::min<uint64_t>(input.size(), payload_remaining));
                    read_stream(artifact, &input[0], input_size);
                    payload_sha.update(&input[0], input_size);
                    payload_remaining -= input_size;
                    input_pos = 0;
                }
                size_t consumed = input_size - input_pos;
                size_t produced = static_cast<size_t>(std::min<uint64_t>(output_buffer.size(), raw_remaining));
                const lzham_decompress_status_t status = lzham_decompress(state,
                    input_size ? &input[input_pos] : NULL, &consumed, &output_buffer[0], &produced, payload_remaining == 0);
                if (consumed > input_size - input_pos)
                    throw std::runtime_error("Decompressor consumed an invalid byte count");
                input_pos += consumed;
                if (produced > raw_remaining)
                    throw std::runtime_error("Decompressor produced excess data");
                if (produced)
                {
                    sink.write(&output_buffer[0], produced);
                    raw_remaining -= produced;
                    sink.prepare();
                }
                if (status >= LZHAM_DECOMP_STATUS_FIRST_FAILURE_CODE)
                    throw std::runtime_error("LZHAM streaming decompression failed");
                if (status == LZHAM_DECOMP_STATUS_HAS_MORE_OUTPUT && raw_remaining == 0)
                    throw std::runtime_error("LZHAM decompressor has excess output beyond declared raw_size");
                if (status == LZHAM_DECOMP_STATUS_SUCCESS)
                {
                    success = true;
                    break;
                }
                if (!consumed && !produced)
                    throw std::runtime_error("LZHAM decompressor made no progress");
            }
        }
        catch (...)
        {
            lzham_decompress_deinit(state);
            throw;
        }
        lzham_decompress_deinit(state);
        if (!success || raw_remaining || payload_remaining || input_pos != input_size || !sink.complete())
            throw std::runtime_error("Archive did not decode to the exact declared payload");
        if (payload_sha.finish() != header.payload_sha256)
            throw std::runtime_error("Compressed payload SHA-256 mismatch");

        uint64_t compared_bytes = 0;
        const bool direct_compare = !source_path.empty();
        if (direct_compare)
            compare_source_files(absolute_path(source_path), temporary, entries, compared_bytes);
        if (!MoveFileW(long_path(temporary).c_str(), long_path(output).c_str()))
            throw std::runtime_error("Cannot atomically publish verified extraction directory");

        std::cout << std::fixed << std::setprecision(6)
            << "mode=unpack\nformat=PPLPAK01\nfiles=" << entries.size()
            << "\noutput_bytes=" << header.raw_size
            << "\nartifact_bytes=" << artifact_size
            << "\nmanifest_sha256=PASS\npayload_sha256=PASS\nper_file_sha256=PASS"
            << "\nadler32=PASS\nexact_compressed_consumption=PASS"
            << "\nsource_byte_comparison=" << (direct_compare ? "PASS" : "NOT_REQUESTED")
            << "\ncompared_files=" << (direct_compare ? entries.size() : 0)
            << "\ncompared_bytes=" << compared_bytes
            << "\natomic_publish=PASS"
            << "\nwall_seconds=" << (wall_seconds() - started)
            << "\npeak_working_set_bytes=" << peak_working_set()
            << "\noutput=" << output_path << "\n";
        return 0;
    }
    catch (...)
    {
        remove_tree(temporary);
        throw;
    }
}

#include "portable_archive02.inc"
#include "portable_archive02_ops.inc"
#include "portable_state.inc"
#include "portable_lazy.inc"
#include "portable_standard.inc"
#include "portable_logging.inc"
#include "portable_standard_ops.inc"
#include "portable_backend.inc"
#include "portable_recovery.inc"

void usage(const char *exe)
{
    std::cerr << "Usage:\n"
        << "  " << exe << " pack <source-root> <git-ls-files-z-list> <new-artifact> [new-raw-corpus]\n"
        << "  " << exe << " unpack <artifact> <new-output-directory> [source-root-for-byte-comparison]\n"
        << "  " << exe << " pack02 <source-root> <git-ls-files-z-list> <packs-directory>\n"
        << "  " << exe << " update02 <source-root> <git-ls-files-z-list> <packs-directory> [--dry-run|--status] [--full] [--cleanup] [--json]\n"
        << "  " << exe << " migrate02 <packs-directory> [--apply]\n"
        << "  " << exe << " verify02 <packs-directory>\n"
        << "  " << exe << " check-volume02 <packs-directory> <python|disk|sources> <index>\n"
        << "  " << exe << " unpack02 <packs-directory> <new-output-directory> [source-root-for-byte-comparison]\n"
        << "  " << exe << " status <fixture-root> --json\n"
        << "  " << exe << " verify <fixture-root> --json\n"
        << "  " << exe << " transition <fixture-root> <ready|hybrid|unpacked> --fixture [--yes]\n"
        << "  " << exe << " status-standard <fixture-root> --json\n"
        << "  " << exe << " verify-standard <fixture-root> --json\n"
        << "  " << exe << " transition-standard <root> <ready|hybrid|development|unpacked> <--fixture|--production> [--yes]\n"
        << "  " << exe << " recover-standard <root> <--fixture|--production> [--yes] [--json]\n"
        << "  " << exe << " ensure-backend-standard <root> <asr-cpu|asr-vulkan|asr-cuda> <--fixture|--production> [--json]\n"
        << "  " << exe << " finalize-standard <root> --delete-packs <--fixture|--production> --yes\n";
}

} // namespace

int app_main(int argc, char **argv)
{
    try
    {
        if (argc >= 2 && std::string(argv[1]) == "pack" && (argc == 5 || argc == 6))
            return pack(argv[2], argv[3], argv[4], argc == 6 ? argv[5] : "");
        if (argc >= 2 && std::string(argv[1]) == "unpack" && (argc == 4 || argc == 5))
            return unpack(argv[2], argv[3], argc == 5 ? argv[4] : "");
        if (argc >= 2 && std::string(argv[1]) == "pack02" && argc == 5)
            return pack02(argv[2], argv[3], argv[4]);
        if (argc >= 5 && std::string(argv[1]) == "update02")
        {
            bool dry_run = false, full_rebuild = false, cleanup_old = false, status_only = false, json = false;
            for (int i = 5; i != argc; ++i)
            {
                const std::string argument = argv[i];
                if (argument == "--dry-run") dry_run = true;
                else if (argument == "--status") status_only = true;
                else if (argument == "--full") full_rebuild = true;
                else if (argument == "--cleanup") cleanup_old = true;
                else if (argument == "--json") json = true;
                else
                {
                    usage(argv[0]);
                    return 1;
                }
            }
            if (dry_run && status_only)
            {
                usage(argv[0]);
                return 1;
            }
            return pack02(argv[2], argv[3], argv[4], dry_run, full_rebuild, cleanup_old,
                status_only, json, "update02");
        }
        if (argc >= 3 && std::string(argv[1]) == "migrate02")
        {
            bool apply = false;
            for (int i = 3; i != argc; ++i)
            {
                if (std::string(argv[i]) == "--apply") apply = true;
                else
                {
                    usage(argv[0]);
                    return 1;
                }
            }
            return migrate02(argv[2], apply);
        }
        if (argc >= 2 && std::string(argv[1]) == "verify02" && argc == 3)
            return verify02(argv[2]);
        if (argc >= 2 && std::string(argv[1]) == "check-volume02" && argc == 5)
            return check_volume02(argv[2], argv[3], static_cast<uint32_t>(std::strtoul(argv[4], NULL, 10)));
        if (argc >= 2 && std::string(argv[1]) == "unpack02" && (argc == 4 || argc == 5))
            return unpack02(argv[2], argv[3], argc == 5 ? argv[4] : "");
        if (argc == 4 && std::string(argv[1]) == "status" && std::string(argv[3]) == "--json")
            return status02(absolute_path(argv[2]), false);
        if (argc == 4 && std::string(argv[1]) == "verify" && std::string(argv[3]) == "--json")
            return status02(absolute_path(argv[2]), true);
        if (argc >= 5 && std::string(argv[1]) == "transition")
        {
            bool fixture = false, confirmed = false;
            for (int i = 4; i != argc; ++i)
            {
                fixture = fixture || std::string(argv[i]) == "--fixture";
                confirmed = confirmed || std::string(argv[i]) == "--yes";
            }
            return transition02(absolute_path(argv[2]), argv[3], fixture, confirmed);
        }
        if (argc == 4 && std::string(argv[1]) == "status-standard" && std::string(argv[3]) == "--json")
            return status_standard02(absolute_path(argv[2]), false);
        if (argc == 4 && std::string(argv[1]) == "verify-standard" && std::string(argv[3]) == "--json")
            return status_standard02(absolute_path(argv[2]), true);
        if (argc >= 5 && std::string(argv[1]) == "transition-standard")
        {
            bool fixture = false, confirmed = false, production = false;
            for (int i = 4; i != argc; ++i)
            {
                const std::string argument = argv[i];
                if (argument == "--fixture") fixture = true;
                else if (argument == "--production") production = true;
                else if (argument == "--yes") confirmed = true;
                else
                {
                    usage(argv[0]);
                    return 1;
                }
            }
            return transition_standard02(absolute_path(argv[2]), argv[3], fixture, confirmed, production);
        }
        if (argc >= 4 && std::string(argv[1]) == "ensure-backend-standard")
        {
            bool fixture = false, production = false;
            for (int i = 4; i != argc; ++i)
            {
                const std::string argument = argv[i];
                if (argument == "--fixture") fixture = true;
                else if (argument == "--production") production = true;
                else if (argument == "--json") { }
                else
                {
                    usage(argv[0]);
                    return 1;
                }
            }
            return ensure_backend02(absolute_path(argv[2]), argv[3], fixture, production);
        }
        if (argc >= 3 && std::string(argv[1]) == "recover-standard")
        {
            bool fixture = false, confirmed = false, production = false;
            for (int i = 3; i != argc; ++i)
            {
                const std::string argument = argv[i];
                if (argument == "--fixture") fixture = true;
                else if (argument == "--production") production = true;
                else if (argument == "--yes") confirmed = true;
                else if (argument == "--json") { }
                else
                {
                    usage(argv[0]);
                    return 1;
                }
            }
            return recover_standard02(absolute_path(argv[2]), fixture, confirmed, production);
        }
        if (argc >= 3 && std::string(argv[1]) == "finalize-standard")
        {
            if (argc != 6)
            {
                usage(argv[0]);
                return 1;
            }
            bool delete_packs = false, fixture = false, confirmed = false, production = false;
            for (int i = 3; i != argc; ++i)
            {
                const std::string argument = argv[i];
                if (argument == "--delete-packs") delete_packs = true;
                else if (argument == "--fixture") fixture = true;
                else if (argument == "--production") production = true;
                else if (argument == "--yes") confirmed = true;
                else
                {
                    usage(argv[0]);
                    return 1;
                }
            }
            return finalize_standard02(absolute_path(argv[2]), delete_packs, fixture, confirmed, production);
        }
        usage(argv[0]);
        return 1;
    }
    catch (const std::exception &error)
    {
        std::cerr << "ERROR: " << error.what() << "\n";
        return 2;
    }
}

int wmain(int argc, wchar_t **argv)
{
    try
    {
        std::vector<std::string> converted;
        converted.reserve(argc);
        for (int i = 0; i != argc; ++i)
            converted.push_back(wide_to_utf8(argv[i]));
        std::vector<char *> arguments;
        arguments.reserve(argc);
        for (int i = 0; i != argc; ++i)
            arguments.push_back(const_cast<char *>(converted[i].c_str()));
        return app_main(argc, &arguments[0]);
    }
    catch (const std::exception &error)
    {
        std::cerr << "ERROR: " << error.what() << "\n";
        return 2;
    }
}
