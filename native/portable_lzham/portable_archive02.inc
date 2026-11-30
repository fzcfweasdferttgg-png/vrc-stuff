// Experimental additive PPLPAK02 grouped multi-volume format.
// Included by portable_archive.cpp so the reviewed PPLPAK01 helpers stay reusable.

const uint64_t PPL02_MAX_VOLUME_BYTES = 96ULL * 1024 * 1024;
const uint64_t PPL02_RAW_BLOCK_BYTES = 16ULL * 1024 * 1024;
const uint32_t PPL02_MANIFEST_HEADER_SIZE = 128;
const uint32_t PPL02_VOLUME_HEADER_SIZE = 64;
const char PPL02_MANIFEST_MAGIC[8] = { 'P', 'P', 'L', 'G', 'E', 'N', '0', '2' };
const char PPL02_VOLUME_MAGIC[8] = { 'P', 'P', 'L', 'V', 'O', 'L', '0', '2' };
const char *PPL02_GROUP_NAMES[3] = { "python", "disk", "sources" };

struct Group02
{
    std::string name;
    uint64_t first_file;
    uint64_t file_count;
    uint64_t first_volume;
    uint64_t volume_count;
    uint64_t raw_size;
    Group02() : first_file(0), file_count(0), first_volume(0), volume_count(0), raw_size(0) {}
};

struct File02
{
    Entry entry;
    uint32_t group;
    uint64_t raw_offset;
    File02() : group(0), raw_offset(0) {}
};

struct Volume02
{
    uint32_t group;
    uint32_t index;
    uint64_t raw_offset;
    uint64_t raw_size;
    uint64_t file_size;
    Bytes sha256;
    Volume02() : group(0), index(0), raw_offset(0), raw_size(0), file_size(0), sha256(32, 0) {}
};

struct Manifest02
{
    uint32_t dict_log2;
    uint32_t table_rate;
    uint32_t level;
    uint32_t flags;
    uint64_t max_volume_bytes;
    uint64_t total_raw_size;
    uint64_t total_volume_bytes;
    std::vector<Group02> groups;
    std::vector<File02> files;
    std::vector<Volume02> volumes;
    Manifest02() : dict_log2(23), table_rate(0), level(LZHAM_COMP_LEVEL_DEFAULT),
        flags(LZHAM_COMP_FLAG_DETERMINISTIC_PARSING), max_volume_bytes(PPL02_MAX_VOLUME_BYTES),
        total_raw_size(0), total_volume_bytes(0) {}
};

struct Loaded02
{
    std::string id;
    std::string directory_name;
    std::wstring generation_dir;
    Manifest02 manifest;
};

void create_directories02(const std::wstring &path)
{
    const std::wstring normalized = slashes_to_windows(path);
    for (size_t pos = 3; pos <= normalized.size(); ++pos)
    {
        if (pos != normalized.size() && normalized[pos] != L'\\')
            continue;
        const std::wstring prefix = normalized.substr(0, pos);
        if (prefix.empty() || prefix == L"\\")
            continue;
        if (!CreateDirectoryW(long_path(prefix).c_str(), NULL) && GetLastError() != ERROR_ALREADY_EXISTS)
            throw std::runtime_error("Cannot create PPLPAK02 directory");
    }
}

Bytes read_bytes02(const std::wstring &path, uint64_t maximum_size)
{
    FileReader reader;
    reader.open(path);
    const uint64_t size = reader.size();
    if (size > maximum_size || size > std::numeric_limits<size_t>::max())
        throw std::runtime_error("PPLPAK02 input exceeds its size limit");
    Bytes data(static_cast<size_t>(size));
    size_t offset = 0;
    while (offset < data.size())
    {
        const size_t got = reader.read(&data[offset], data.size() - offset);
        if (!got)
            throw std::runtime_error("Truncated PPLPAK02 input");
        offset += got;
    }
    reader.close();
    return data;
}

void write_bytes02(const std::wstring &path, const Bytes &data, bool flush)
{
    FileWriter writer;
    writer.open_new(path);
    if (!data.empty())
        writer.write(&data[0], data.size());
    if (flush)
        writer.flush();
    writer.close();
}

std::wstring volume_path02(const std::wstring &generation_dir, const std::string &group, uint32_t index)
{
    char name[64];
    sprintf_s(name, sizeof(name), "v%06u.pplv", static_cast<unsigned int>(index));
    return generation_dir + L"\\" + utf8_to_wide(group) + L"\\" + utf8_to_wide(name);
}

bool file02_group_less(const File02 &a, const File02 &b)
{
    return a.group < b.group;
}

bool path_prefix02(const std::string &path, const char *prefix)
{
    const size_t length = std::strlen(prefix);
    return path.size() >= length && path.compare(0, length, prefix) == 0;
}

uint32_t assign_group02(const std::string &path)
{
    if (path_prefix02(path, "runtime/python/"))
        return 0;
    if (path_prefix02(path, "native/build/") ||
        path_prefix02(path, "native/third_party/") ||
        path_prefix02(path, "docs/prompts/"))
        return 1;
    return 2;
}

Bytes volume_header02(const Manifest02 &manifest, uint64_t raw_offset, uint64_t raw_size, uint64_t payload_size)
{
    Bytes out(PPL02_VOLUME_MAGIC, PPL02_VOLUME_MAGIC + 8);
    append_u32(out, PPL02_VOLUME_HEADER_SIZE);
    append_u32(out, 2);
    append_u32(out, manifest.dict_log2);
    append_u32(out, manifest.table_rate);
    append_u32(out, manifest.flags);
    append_u32(out, 0);
    append_u64(out, raw_offset);
    append_u64(out, raw_size);
    append_u64(out, payload_size);
    append_u64(out, 0);
    if (out.size() != PPL02_VOLUME_HEADER_SIZE)
        throw std::runtime_error("Internal PPLPAK02 volume header size error");
    return out;
}

Bytes manifest_bytes02(const Manifest02 &manifest)
{
    Bytes out(PPL02_MANIFEST_MAGIC, PPL02_MANIFEST_MAGIC + 8);
    append_u32(out, PPL02_MANIFEST_HEADER_SIZE);
    append_u32(out, 2);
    append_u32(out, manifest.dict_log2);
    append_u32(out, manifest.table_rate);
    append_u32(out, manifest.level);
    append_u32(out, manifest.flags);
    append_u64(out, manifest.max_volume_bytes);
    append_u64(out, manifest.groups.size());
    append_u64(out, manifest.files.size());
    append_u64(out, manifest.volumes.size());
    append_u64(out, manifest.total_raw_size);
    append_u64(out, manifest.total_volume_bytes);
    while (out.size() < PPL02_MANIFEST_HEADER_SIZE)
        out.push_back(0);

    for (size_t i = 0; i != manifest.groups.size(); ++i)
    {
        const Group02 &group = manifest.groups[i];
        append_u32(out, static_cast<uint32_t>(group.name.size()));
        append_u32(out, 0);
        append_u64(out, group.first_file);
        append_u64(out, group.file_count);
        append_u64(out, group.first_volume);
        append_u64(out, group.volume_count);
        append_u64(out, group.raw_size);
        out.insert(out.end(), group.name.begin(), group.name.end());
    }
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        const File02 &file = manifest.files[i];
        append_u32(out, static_cast<uint32_t>(file.entry.path.size()));
        append_u32(out, file.group);
        append_u64(out, file.raw_offset);
        append_u64(out, file.entry.size);
        out.insert(out.end(), file.entry.sha256.begin(), file.entry.sha256.end());
        out.insert(out.end(), file.entry.path.begin(), file.entry.path.end());
    }
    for (size_t i = 0; i != manifest.volumes.size(); ++i)
    {
        const Volume02 &volume = manifest.volumes[i];
        append_u32(out, volume.group);
        append_u32(out, volume.index);
        append_u64(out, volume.raw_offset);
        append_u64(out, volume.raw_size);
        append_u64(out, volume.file_size);
        out.insert(out.end(), volume.sha256.begin(), volume.sha256.end());
    }
    if (out.size() > MAX_MANIFEST_BYTES)
        throw std::runtime_error("PPLPAK02 manifest exceeds 256 MiB limit");
    return out;
}

Manifest02 parse_manifest02(const Bytes &data)
{
    if (data.size() < PPL02_MANIFEST_HEADER_SIZE ||
        !std::equal(PPL02_MANIFEST_MAGIC, PPL02_MANIFEST_MAGIC + 8, data.begin()))
        throw std::runtime_error("Bad PPLPAK02 generation manifest");
    size_t pos = 8;
    uint32_t header_size, version, dict, table, level, flags;
    uint64_t max_volume, group_count, file_count, volume_count, total_raw, total_volume;
    if (!get_u32(data, pos, header_size) || !get_u32(data, pos, version) ||
        !get_u32(data, pos, dict) || !get_u32(data, pos, table) ||
        !get_u32(data, pos, level) || !get_u32(data, pos, flags) ||
        !get_u64(data, pos, max_volume) || !get_u64(data, pos, group_count) ||
        !get_u64(data, pos, file_count) || !get_u64(data, pos, volume_count) ||
        !get_u64(data, pos, total_raw) || !get_u64(data, pos, total_volume) ||
        header_size != PPL02_MANIFEST_HEADER_SIZE || version != 2 ||
        max_volume != PPL02_MAX_VOLUME_BYTES || group_count != 3 ||
        file_count > MAX_ENTRY_COUNT || volume_count > MAX_ENTRY_COUNT ||
        dict < LZHAM_MIN_DICT_SIZE_LOG2 || dict > LZHAM_MAX_DICT_SIZE_LOG2_X64 ||
        level >= LZHAM_TOTAL_COMP_LEVELS)
        throw std::runtime_error("Invalid PPLPAK02 generation header or limits");
    for (; pos < PPL02_MANIFEST_HEADER_SIZE; ++pos)
        if (data[pos])
            throw std::runtime_error("Nonzero PPLPAK02 reserved header byte");

    Manifest02 manifest;
    manifest.dict_log2 = dict;
    manifest.table_rate = table;
    manifest.level = level;
    manifest.flags = flags;
    manifest.max_volume_bytes = max_volume;
    manifest.total_raw_size = total_raw;
    manifest.total_volume_bytes = total_volume;
    manifest.groups.reserve(static_cast<size_t>(group_count));
    for (uint64_t i = 0; i != group_count; ++i)
    {
        uint32_t name_size, reserved;
        Group02 group;
        if (!get_u32(data, pos, name_size) || !get_u32(data, pos, reserved) || reserved ||
            !get_u64(data, pos, group.first_file) || !get_u64(data, pos, group.file_count) ||
            !get_u64(data, pos, group.first_volume) || !get_u64(data, pos, group.volume_count) ||
            !get_u64(data, pos, group.raw_size) || name_size > 64 || pos > data.size() ||
            data.size() - pos < name_size)
            throw std::runtime_error("Invalid PPLPAK02 group record");
        group.name.assign(reinterpret_cast<const char *>(&data[pos]), name_size);
        pos += name_size;
        if (group.name != PPL02_GROUP_NAMES[i])
            throw std::runtime_error("Unexpected PPLPAK02 group order or name");
        manifest.groups.push_back(group);
    }
    manifest.files.reserve(static_cast<size_t>(file_count));
    for (uint64_t i = 0; i != file_count; ++i)
    {
        uint32_t path_size;
        File02 file;
        if (!get_u32(data, pos, path_size) || !get_u32(data, pos, file.group) ||
            !get_u64(data, pos, file.raw_offset) || !get_u64(data, pos, file.entry.size) ||
            file.group >= group_count || path_size > 32767 || pos > data.size() ||
            data.size() - pos < 32 + path_size)
            throw std::runtime_error("Invalid PPLPAK02 file record");
        file.entry.sha256.assign(data.begin() + pos, data.begin() + pos + 32);
        pos += 32;
        file.entry.path.assign(reinterpret_cast<const char *>(&data[pos]), path_size);
        pos += path_size;
        if (normalize_relative(file.entry.path) != file.entry.path)
            throw std::runtime_error("Noncanonical PPLPAK02 file path");
        manifest.files.push_back(file);
    }
    manifest.volumes.reserve(static_cast<size_t>(volume_count));
    for (uint64_t i = 0; i != volume_count; ++i)
    {
        Volume02 volume;
        if (!get_u32(data, pos, volume.group) || !get_u32(data, pos, volume.index) ||
            !get_u64(data, pos, volume.raw_offset) || !get_u64(data, pos, volume.raw_size) ||
            !get_u64(data, pos, volume.file_size) || volume.group >= group_count ||
            !volume.raw_size || volume.file_size < PPL02_VOLUME_HEADER_SIZE ||
            volume.file_size > max_volume || pos > data.size() || data.size() - pos < 32)
            throw std::runtime_error("Invalid PPLPAK02 volume record");
        volume.sha256.assign(data.begin() + pos, data.begin() + pos + 32);
        pos += 32;
        manifest.volumes.push_back(volume);
    }
    if (pos != data.size())
        throw std::runtime_error("Trailing bytes in PPLPAK02 manifest");

    uint64_t expected_file = 0, expected_volume = 0, all_raw = 0, all_packed = 0;
    std::vector<Entry> all_entries;
    all_entries.reserve(manifest.files.size());
    for (size_t g = 0; g != manifest.groups.size(); ++g)
    {
        const Group02 &group = manifest.groups[g];
        if (group.first_file != expected_file || group.first_volume != expected_volume)
            throw std::runtime_error("Noncontiguous PPLPAK02 group ranges");
        if (group.file_count > std::numeric_limits<uint64_t>::max() - group.first_file ||
            group.volume_count > std::numeric_limits<uint64_t>::max() - group.first_volume)
            throw std::runtime_error("PPLPAK02 group range arithmetic overflow");
        const uint64_t group_file_end = group.first_file + group.file_count;
        const uint64_t group_volume_end = group.first_volume + group.volume_count;
        if (expected_file > manifest.files.size() || group_file_end > manifest.files.size() ||
            expected_volume > manifest.volumes.size() || group_volume_end > manifest.volumes.size())
            throw std::runtime_error("PPLPAK02 group count exceeds manifest vector bounds");
        uint64_t raw = 0;
        std::string previous_path;
        for (uint64_t j = 0; j != group.file_count; ++j, ++expected_file)
        {
            const File02 &file = manifest.files[static_cast<size_t>(expected_file)];
            if (file.group != g || file.raw_offset != raw ||
                (j && previous_path >= file.entry.path) ||
                raw > std::numeric_limits<uint64_t>::max() - file.entry.size)
                throw std::runtime_error("Invalid PPLPAK02 file ordering or range");
            previous_path = file.entry.path;
            raw += file.entry.size;
            all_entries.push_back(file.entry);
        }
        if (raw != group.raw_size || all_raw > std::numeric_limits<uint64_t>::max() - raw)
            throw std::runtime_error("PPLPAK02 group raw size mismatch");
        all_raw += raw;
        uint64_t volume_raw = 0;
        for (uint64_t j = 0; j != group.volume_count; ++j, ++expected_volume)
        {
            const Volume02 &volume = manifest.volumes[static_cast<size_t>(expected_volume)];
            if (volume.group != g || volume.index != j || volume.raw_offset != volume_raw ||
                volume_raw > raw || volume.raw_size > raw - volume_raw ||
                all_packed > std::numeric_limits<uint64_t>::max() - volume.file_size)
                throw std::runtime_error("Invalid PPLPAK02 volume ordering or range");
            volume_raw += volume.raw_size;
            all_packed += volume.file_size;
        }
        if (volume_raw != raw || (!raw && group.volume_count) || (raw && !group.volume_count))
            throw std::runtime_error("PPLPAK02 volumes do not cover their group");
        expected_file = group_file_end;
        expected_volume = group_volume_end;
    }
    if (expected_file != manifest.files.size() || expected_volume != manifest.volumes.size() ||
        all_raw != manifest.total_raw_size || all_packed != manifest.total_volume_bytes)
        throw std::runtime_error("PPLPAK02 manifest totals mismatch");
    validate_entries(all_entries);
    return manifest;
}

std::string generation_id02(const Bytes &manifest)
{
    Sha256 sha;
    if (!manifest.empty())
        sha.update(&manifest[0], manifest.size());
    return hex_digest(sha.finish());
}

void validate_inventory02(const Loaded02 &loaded)
{
    std::set<std::wstring> root_expected;
    root_expected.insert(L"generation.pplm");
    for (size_t g = 0; g != loaded.manifest.groups.size(); ++g)
        root_expected.insert(utf8_to_wide(loaded.manifest.groups[g].name));
    WIN32_FIND_DATAW data;
    HANDLE find = FindFirstFileW(long_path(loaded.generation_dir + L"\\*").c_str(), &data);
    if (find == INVALID_HANDLE_VALUE)
        throw std::runtime_error("Cannot enumerate PPLPAK02 generation");
    do
    {
        if (!std::wcscmp(data.cFileName, L".") || !std::wcscmp(data.cFileName, L".."))
            continue;
        if (!root_expected.count(data.cFileName))
        {
            FindClose(find);
            throw std::runtime_error("Unexpected file in PPLPAK02 generation root");
        }
    } while (FindNextFileW(find, &data));
    FindClose(find);

    for (size_t g = 0; g != loaded.manifest.groups.size(); ++g)
    {
        const Group02 &group = loaded.manifest.groups[g];
        const std::wstring group_dir = loaded.generation_dir + L"\\" + utf8_to_wide(group.name);
        if (!exists(group_dir))
        {
            if (group.volume_count)
                throw std::runtime_error("Missing PPLPAK02 group directory");
            continue;
        }
        std::set<std::wstring> expected;
        for (uint64_t j = 0; j != group.volume_count; ++j)
        {
            char name[64];
            sprintf_s(name, sizeof(name), "v%06u.pplv", static_cast<unsigned int>(j));
            expected.insert(utf8_to_wide(name));
        }
        find = FindFirstFileW(long_path(group_dir + L"\\*").c_str(), &data);
        if (find == INVALID_HANDLE_VALUE)
            throw std::runtime_error("Cannot enumerate PPLPAK02 group");
        do
        {
            if (!std::wcscmp(data.cFileName, L".") || !std::wcscmp(data.cFileName, L".."))
                continue;
            if ((data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) || !expected.count(data.cFileName))
            {
                FindClose(find);
                throw std::runtime_error("Unexpected or duplicate PPLPAK02 volume inventory entry");
            }
        } while (FindNextFileW(find, &data));
        FindClose(find);
    }
}

bool generation_hash_name02(const std::string &name)
{
    if (name.size() != 64)
        return false;
    for (size_t i = 0; i != 64; ++i)
        if (!((name[i] >= '0' && name[i] <= '9') || (name[i] >= 'a' && name[i] <= 'f')))
            return false;
    return true;
}

bool generation_short_name02(const std::string &name)
{
    if (name.size() != 9 || name[0] != 'v')
        return false;
    for (size_t i = 1; i != name.size(); ++i)
        if (name[i] < '0' || name[i] > '9')
            return false;
    return true;
}

bool generation_pointer02(const Bytes &current, std::string &pointer)
{
    size_t content_size = current.size();
    if (content_size && current[content_size - 1] == '\n')
    {
        --content_size;
        if (content_size && current[content_size - 1] == '\r')
            --content_size;
    }
    if (content_size != 64 && content_size != 9)
        return false;
    pointer.assign(reinterpret_cast<const char *>(&current[0]), content_size);
    return generation_hash_name02(pointer) || generation_short_name02(pointer);
}

Loaded02 load_generation02(const std::wstring &packs_root, bool validate_volumes = true)
{
    const std::wstring current_path = packs_root + L"\\current";
    const Bytes current = read_bytes02(current_path, 128);
    std::string pointer;
    if (!generation_pointer02(current, pointer))
        throw std::runtime_error("Invalid PPLPAK02 current pointer or generation ID");
    Loaded02 loaded;
    loaded.directory_name = pointer;
    const bool legacy_hash = generation_hash_name02(pointer);
    loaded.generation_dir = packs_root + L"\\generations\\" + utf8_to_wide(pointer);
    const Bytes manifest = read_bytes02(loaded.generation_dir + L"\\generation.pplm", MAX_MANIFEST_BYTES);
    loaded.id = generation_id02(manifest);
    if (!generation_hash_name02(loaded.id) || (legacy_hash && loaded.id != pointer))
        throw std::runtime_error("PPLPAK02 generation ID mismatch");
    loaded.manifest = parse_manifest02(manifest);
    if (validate_volumes)
        validate_inventory02(loaded);
    return loaded;
}
