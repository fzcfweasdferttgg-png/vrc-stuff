// PPLPAK02 volume operations, included after portable_archive02.inc.

void write_volume02(Manifest02 &manifest, const std::wstring &staging, uint32_t group_index,
    uint64_t raw_offset, const Byte *data, size_t raw_size)
{
    if (!raw_size)
        throw std::runtime_error("Cannot write an empty PPLPAK02 volume");
    lzham_compress_params params;
    std::memset(&params, 0, sizeof(params));
    params.m_struct_size = sizeof(params);
    params.m_dict_size_log2 = manifest.dict_log2;
    params.m_level = static_cast<lzham_compress_level>(manifest.level);
    params.m_max_helper_threads = 0;
    params.m_compress_flags = manifest.flags;

    const size_t output_capacity = static_cast<size_t>(PPL02_MAX_VOLUME_BYTES - PPL02_VOLUME_HEADER_SIZE);
    Bytes compressed(output_capacity);
    size_t compressed_size = compressed.size();
    lzham_uint32 adler = 0;
    const lzham_compress_status_t status = lzham_compress_memory(&params, &compressed[0], &compressed_size,
        data, raw_size, &adler);
    if (status == LZHAM_COMP_STATUS_OUTPUT_BUF_TOO_SMALL)
    {
        Bytes().swap(compressed);
        if (raw_size < 2)
            throw std::runtime_error("Cannot split PPLPAK02 volume below one byte");
        const size_t left = raw_size / 2;
        write_volume02(manifest, staging, group_index, raw_offset, data, left);
        write_volume02(manifest, staging, group_index, raw_offset + left, data + left, raw_size - left);
        return;
    }
    if (status != LZHAM_COMP_STATUS_SUCCESS)
        throw std::runtime_error("PPLPAK02 LZHAM volume compression failed");

    Group02 &group = manifest.groups[group_index];
    Volume02 volume;
    volume.group = group_index;
    volume.index = static_cast<uint32_t>(group.volume_count);
    volume.raw_offset = raw_offset;
    volume.raw_size = raw_size;
    volume.file_size = PPL02_VOLUME_HEADER_SIZE + compressed_size;
    if (volume.file_size > manifest.max_volume_bytes)
        throw std::runtime_error("PPLPAK02 volume exceeds 96 MiB cap");
    const Bytes header = volume_header02(manifest, raw_offset, raw_size, compressed_size);
    create_directories02(staging + L"\\" + utf8_to_wide(group.name));
    const std::wstring path = volume_path02(staging, group.name, volume.index);
    FileWriter writer;
    writer.open_new(path);
    Sha256 sha;
    sha.update(&header[0], header.size());
    sha.update(&compressed[0], compressed_size);
    writer.write(&header[0], header.size());
    writer.write(&compressed[0], compressed_size);
    writer.flush();
    writer.close();
    volume.sha256 = sha.finish();
    if (manifest.total_volume_bytes > std::numeric_limits<uint64_t>::max() - volume.file_size)
        throw std::runtime_error("PPLPAK02 total volume size overflow");
    manifest.total_volume_bytes += volume.file_size;
    manifest.volumes.push_back(volume);
    ++group.volume_count;
}

void process_group02(const std::wstring &source_root, Manifest02 &manifest, uint32_t group_index,
    const std::wstring &staging)
{
    Group02 &group = manifest.groups[group_index];
    group.first_volume = manifest.volumes.size();
    Bytes block;
    block.reserve(static_cast<size_t>(PPL02_RAW_BLOCK_BYTES));
    uint64_t block_offset = 0;
    Bytes input(IO_SIZE);
    for (uint64_t i = 0; i != group.file_count; ++i)
    {
        File02 &file = manifest.files[static_cast<size_t>(group.first_file + i)];
        FileReader reader;
        reader.open(source_file_path(source_root, file.entry.path));
        Sha256 second_sha;
        uint64_t file_total = 0;
        for (;;)
        {
            const size_t got = reader.read(&input[0], input.size());
            if (!got)
                break;
            second_sha.update(&input[0], got);
            file_total += got;
            size_t consumed = 0;
            while (consumed < got)
            {
                if (block.empty())
                    block_offset = file.raw_offset + file_total - got + consumed;
                const size_t room = static_cast<size_t>(PPL02_RAW_BLOCK_BYTES) - block.size();
                const size_t chunk = std::min(room, got - consumed);
                block.insert(block.end(), input.begin() + consumed, input.begin() + consumed + chunk);
                consumed += chunk;
                if (block.size() == PPL02_RAW_BLOCK_BYTES)
                {
                    write_volume02(manifest, staging, group_index, block_offset, &block[0], block.size());
                    block.clear();
                }
            }
        }
        reader.close();
        if (file_total != file.entry.size || second_sha.finish() != file.entry.sha256)
            throw std::runtime_error("Source changed during PPLPAK02 packing: " + file.entry.path);
    }
    if (!block.empty())
        write_volume02(manifest, staging, group_index, block_offset, &block[0], block.size());
    if (manifest.volumes.size() - group.first_volume != group.volume_count)
        throw std::runtime_error("Internal PPLPAK02 group volume count mismatch");
}

class HashSink02
{
    const Manifest02 &manifest_;
    const Group02 &group_;
    uint64_t index_;
    uint64_t remaining_;
    Sha256 sha_;
public:
    HashSink02(const Manifest02 &manifest, const Group02 &group)
        : manifest_(manifest), group_(group), index_(0), remaining_(0) {}
    void prepare()
    {
        while (index_ < group_.file_count && remaining_ == 0)
        {
            const File02 &file = manifest_.files[static_cast<size_t>(group_.first_file + index_)];
            if (file.entry.size)
                break;
            if (sha_.finish() != file.entry.sha256)
                throw std::runtime_error("PPLPAK02 empty-file SHA-256 mismatch");
            ++index_;
            sha_.reset();
        }
        if (index_ < group_.file_count && remaining_ == 0)
            remaining_ = manifest_.files[static_cast<size_t>(group_.first_file + index_)].entry.size;
    }
    void write(const Byte *data, size_t size)
    {
        while (size)
        {
            prepare();
            if (index_ == group_.file_count)
                throw std::runtime_error("PPLPAK02 decoded data exceeds group files");
            const File02 &file = manifest_.files[static_cast<size_t>(group_.first_file + index_)];
            const size_t chunk = static_cast<size_t>(std::min<uint64_t>(size, remaining_));
            sha_.update(data, chunk);
            data += chunk;
            size -= chunk;
            remaining_ -= chunk;
            if (!remaining_)
            {
                if (sha_.finish() != file.entry.sha256)
                    throw std::runtime_error("PPLPAK02 per-file SHA-256 mismatch: " + file.entry.path);
                ++index_;
                sha_.reset();
            }
        }
    }
    bool complete()
    {
        prepare();
        return index_ == group_.file_count;
    }
};

Bytes decode_volume02(const Loaded02 &loaded, const Volume02 &volume)
{
    const Group02 &group = loaded.manifest.groups[volume.group];
    const std::wstring path = volume_path02(loaded.generation_dir, group.name, volume.index);
    const Bytes data = read_bytes02(path, loaded.manifest.max_volume_bytes);
    if (data.size() != volume.file_size)
        throw std::runtime_error("PPLPAK02 volume file size mismatch");
    Sha256 file_sha;
    file_sha.update(&data[0], data.size());
    if (file_sha.finish() != volume.sha256)
        throw std::runtime_error("PPLPAK02 per-volume SHA-256 mismatch");
    if (!std::equal(PPL02_VOLUME_MAGIC, PPL02_VOLUME_MAGIC + 8, data.begin()))
        throw std::runtime_error("Bad PPLPAK02 volume magic");
    size_t pos = 8;
    uint32_t header_size, version, dict, table, flags, reserved;
    uint64_t raw_offset, raw_size, payload_size, trailing;
    if (!get_u32(data, pos, header_size) || !get_u32(data, pos, version) ||
        !get_u32(data, pos, dict) || !get_u32(data, pos, table) ||
        !get_u32(data, pos, flags) || !get_u32(data, pos, reserved) ||
        !get_u64(data, pos, raw_offset) || !get_u64(data, pos, raw_size) ||
        !get_u64(data, pos, payload_size) || !get_u64(data, pos, trailing) ||
        header_size != PPL02_VOLUME_HEADER_SIZE || version != 2 || reserved || trailing ||
        dict != loaded.manifest.dict_log2 || table != loaded.manifest.table_rate ||
        flags != loaded.manifest.flags || raw_offset != volume.raw_offset ||
        raw_size != volume.raw_size || payload_size != data.size() - PPL02_VOLUME_HEADER_SIZE)
        throw std::runtime_error("PPLPAK02 volume header mismatch");

    Bytes raw(static_cast<size_t>(raw_size));
    lzham_decompress_params params;
    std::memset(&params, 0, sizeof(params));
    params.m_struct_size = sizeof(params);
    params.m_dict_size_log2 = dict;
    params.m_table_update_rate = table;
    params.m_decompress_flags = LZHAM_DECOMP_FLAG_COMPUTE_ADLER32;
    lzham_decompress_state_ptr state = lzham_decompress_init(&params);
    if (!state)
        throw std::runtime_error("PPLPAK02 decompressor initialization failed");
    size_t input_offset = 0;
    size_t raw_written = 0;
    try
    {
        for (;;)
        {
            size_t consumed = static_cast<size_t>(payload_size) - input_offset;
            size_t produced = raw.size() - raw_written;
            const Byte *input = consumed ? &data[PPL02_VOLUME_HEADER_SIZE + input_offset] : NULL;
            Byte *output = produced ? &raw[raw_written] : &raw[0];
            const lzham_decompress_status_t status = lzham_decompress(state, input, &consumed,
                output, &produced, true);
            if (consumed > static_cast<size_t>(payload_size) - input_offset ||
                produced > raw.size() - raw_written)
                throw std::runtime_error("PPLPAK02 decompressor returned invalid sizes");
            input_offset += consumed;
            raw_written += produced;
            if (status >= LZHAM_DECOMP_STATUS_FIRST_FAILURE_CODE)
                throw std::runtime_error("PPLPAK02 LZHAM volume decompression failed");
            if (status == LZHAM_DECOMP_STATUS_HAS_MORE_OUTPUT && raw_written == raw.size())
                throw std::runtime_error("PPLPAK02 volume has excess uncompressed output");
            if (status == LZHAM_DECOMP_STATUS_SUCCESS)
                break;
            if (!consumed && !produced)
                throw std::runtime_error("PPLPAK02 volume decompressor made no progress");
        }
    }
    catch (...)
    {
        lzham_decompress_deinit(state);
        throw;
    }
    lzham_decompress_deinit(state);
    if (raw_written != raw.size())
        throw std::runtime_error("PPLPAK02 volume raw output size mismatch");
    if (input_offset != payload_size)
        throw std::runtime_error("PPLPAK02 trailing compressed payload");
    return raw;
}

void verify_loaded02(const Loaded02 &loaded)
{
    for (size_t g = 0; g != loaded.manifest.groups.size(); ++g)
    {
        const Group02 &group = loaded.manifest.groups[g];
        HashSink02 sink(loaded.manifest, group);
        for (uint64_t j = 0; j != group.volume_count; ++j)
        {
            const Volume02 &volume = loaded.manifest.volumes[static_cast<size_t>(group.first_volume + j)];
            const Bytes raw = decode_volume02(loaded, volume);
            sink.write(&raw[0], raw.size());
        }
        if (!sink.complete())
            throw std::runtime_error("PPLPAK02 group verification incomplete");
    }
}

void publish_current02(const std::wstring &packs_root, const std::string &directory_name)
{
    if (!generation_hash_name02(directory_name) && !generation_short_name02(directory_name))
        throw std::runtime_error("Invalid PPLPAK02 generation directory name");
    char suffix[64];
    sprintf_s(suffix, sizeof(suffix), ".current.tmp-%lu-%lu", static_cast<unsigned long>(GetCurrentProcessId()),
        static_cast<unsigned long>(GetTickCount()));
    const std::wstring temporary = packs_root + L"\\" + utf8_to_wide(suffix);
    const std::wstring current = packs_root + L"\\current";
    try
    {
        Bytes content(directory_name.begin(), directory_name.end());
        content.push_back('\n');
        write_bytes02(temporary, content, true);
        if (!MoveFileExW(long_path(temporary).c_str(), long_path(current).c_str(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH))
            throw std::runtime_error("Cannot atomically publish PPLPAK02 current pointer");
    }
    catch (...)
    {
        DeleteFileW(long_path(temporary).c_str());
        throw;
    }
}

std::string next_generation_directory02(const std::wstring &packs_root)
{
    const std::wstring generations = packs_root + L"\\generations";
    unsigned long long next = 1;
    WIN32_FIND_DATAW data;
    HANDLE find = FindFirstFileW(long_path(generations + L"\\*").c_str(), &data);
    if (find != INVALID_HANDLE_VALUE)
    {
        do
        {
            if (!(data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
                (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT))
                continue;
            const std::string name = wide_to_utf8(data.cFileName);
            if (generation_short_name02(name))
            {
                const unsigned long long value = std::strtoull(name.substr(1).c_str(), NULL, 10);
                if (value >= next)
                    next = value + 1;
            }
        } while (FindNextFileW(find, &data));
        FindClose(find);
    }
    char name[16];
    sprintf_s(name, sizeof(name), "v%08llu", next);
    return name;
}

bool find_existing_generation02(const std::wstring &packs_root, const Bytes &manifest_data, Loaded02 &existing)
{
    const std::wstring generations = packs_root + L"\\generations";
    if (exists(packs_root + L"\\current"))
    {
        try
        {
            Loaded02 loaded = load_generation02(packs_root, false);
            const Bytes manifest = read_bytes02(loaded.generation_dir + L"\\generation.pplm", MAX_MANIFEST_BYTES);
            if (manifest == manifest_data)
            {
                existing = loaded;
                return true;
            }
        }
        catch (const std::exception &)
        {
        }
    }
    WIN32_FIND_DATAW data;
    HANDLE find = FindFirstFileW(long_path(generations + L"\\*").c_str(), &data);
    if (find == INVALID_HANDLE_VALUE)
        return false;
    bool found = false;
    do
    {
        if (!(data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
            (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT))
            continue;
        const std::string name = wide_to_utf8(data.cFileName);
        if (!generation_hash_name02(name) && !generation_short_name02(name))
            continue;
        try
        {
            const std::wstring directory = generations + L"\\" + data.cFileName;
            const Bytes manifest = read_bytes02(directory + L"\\generation.pplm", MAX_MANIFEST_BYTES);
            if (manifest != manifest_data)
                continue;
            existing.id = generation_id02(manifest);
            existing.directory_name = name;
            existing.generation_dir = directory;
            existing.manifest = parse_manifest02(manifest);
            found = true;
            break;
        }
        catch (const std::exception &)
        {
        }
    } while (FindNextFileW(find, &data));
    FindClose(find);
    return found;
}

bool group_content_equal02(const Manifest02 &previous, uint32_t group_index, const Manifest02 &current)
{
    const Group02 &old_group = previous.groups[group_index];
    const Group02 &new_group = current.groups[group_index];
    if (old_group.file_count != new_group.file_count || old_group.raw_size != new_group.raw_size)
        return false;
    for (uint64_t i = 0; i != old_group.file_count; ++i)
    {
        const File02 &old_file = previous.files[static_cast<size_t>(old_group.first_file + i)];
        const File02 &new_file = current.files[static_cast<size_t>(new_group.first_file + i)];
        if (old_file.entry.path != new_file.entry.path || old_file.entry.size != new_file.entry.size ||
            old_file.entry.sha256 != new_file.entry.sha256 || old_file.raw_offset != new_file.raw_offset)
            return false;
    }
    return true;
}

void reuse_group02(const Loaded02 &previous, Manifest02 &manifest, uint32_t group_index,
    const std::wstring &staging, const std::wstring &source_root)
{
    const Group02 &old_group = previous.manifest.groups[group_index];
    Group02 &new_group = manifest.groups[group_index];
    new_group.first_volume = manifest.volumes.size();
    create_directories02(staging + L"\\" + utf8_to_wide(new_group.name));
    Bytes buffer(IO_SIZE);
    for (uint64_t i = 0; i != old_group.volume_count; ++i)
    {
        const Volume02 &old_volume = previous.manifest.volumes[static_cast<size_t>(old_group.first_volume + i)];
        Volume02 volume = old_volume;
        const std::wstring source = volume_path02(previous.generation_dir, old_group.name, old_volume.index);
        const std::wstring destination = volume_path02(staging, new_group.name, new_group.volume_count);
        FileReader reader;
        FileWriter writer;
        Sha256 sha;
        reader.open(source);
        if (reader.size() != old_volume.file_size)
            throw std::runtime_error("PPLPAK02 reused volume size mismatch");
        writer.open_new(destination);
        uint64_t total = 0;
        for (;;)
        {
            const size_t got = reader.read(&buffer[0], buffer.size());
            if (!got)
                break;
            sha.update(&buffer[0], got);
            writer.write(&buffer[0], got);
            total += got;
        }
        reader.close();
        writer.flush();
        writer.close();
        if (total != old_volume.file_size || sha.finish() != old_volume.sha256)
            throw std::runtime_error("PPLPAK02 reused volume SHA-256 mismatch");
        if (manifest.total_volume_bytes > std::numeric_limits<uint64_t>::max() - volume.file_size)
            throw std::runtime_error("PPLPAK02 total reused volume size overflow");
        manifest.total_volume_bytes += volume.file_size;
        manifest.volumes.push_back(volume);
        ++new_group.volume_count;
    }
    for (uint64_t i = 0; i != new_group.file_count; ++i)
    {
        const File02 &file = manifest.files[static_cast<size_t>(new_group.first_file + i)];
        Entry actual;
        actual.path = file.entry.path;
        hash_source_file(source_root, actual);
        if (actual.size != file.entry.size || actual.sha256 != file.entry.sha256)
            throw std::runtime_error("Source changed during PPLPAK02 group reuse: " + file.entry.path);
    }
}

bool update_generation_name02(const std::wstring &name)
{
    const std::string text = wide_to_utf8(name);
    return generation_hash_name02(text) || generation_short_name02(text);
}

size_t cleanup_old_generations02(const std::wstring &packs_root, const std::string &current_directory)
{
    const std::wstring generations = packs_root + L"\\generations";
    WIN32_FIND_DATAW data;
    HANDLE find = FindFirstFileW(long_path(generations + L"\\*").c_str(), &data);
    if (find == INVALID_HANDLE_VALUE)
        throw std::runtime_error("PACK_OLD_GENERATION_CLEANUP_FAILED");
    size_t removed = 0;
    try
    {
        do
        {
            if (!std::wcscmp(data.cFileName, L".") || !std::wcscmp(data.cFileName, L"..") ||
                !(data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
                (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) ||
                !update_generation_name02(data.cFileName) || wide_to_utf8(data.cFileName) == current_directory)
                continue;
            const std::wstring candidate = generations + L"\\" + data.cFileName;
            try
            {
                const Bytes manifest = read_bytes02(candidate + L"\\generation.pplm", MAX_MANIFEST_BYTES);
                const std::string directory_name = wide_to_utf8(data.cFileName);
                const std::string id = generation_id02(manifest);
                if (!generation_hash_name02(id))
                    continue;
                Loaded02 old;
                old.id = id;
                old.directory_name = directory_name;
                old.generation_dir = candidate;
                old.manifest = parse_manifest02(manifest);
                validate_inventory02(old);
            }
            catch (const std::exception &)
            {
                // Cleanup never guesses about an unrecognized or damaged directory.
                continue;
            }
            remove_tree(candidate);
            if (exists(candidate))
                throw std::runtime_error("PACK_OLD_GENERATION_CLEANUP_FAILED: packs/generations/" +
                    wide_to_utf8(data.cFileName));
            ++removed;
        } while (FindNextFileW(find, &data));
    }
    catch (...)
    {
        FindClose(find);
        throw;
    }
    FindClose(find);
    return removed;
}

bool migration_pack_volumes_absent02(const Loaded02 &loaded)
{
    for (size_t i = 0; i != loaded.manifest.volumes.size(); ++i)
    {
        const Volume02 &volume = loaded.manifest.volumes[i];
        if (exists(volume_path02(loaded.generation_dir, PPL02_GROUP_NAMES[volume.group], volume.index)))
            return false;
    }
    return true;
}

std::string migration_verification02(const std::wstring &packs_root, const Loaded02 &loaded)
{
    try
    {
        verify_loaded02(loaded);
        return "deep-volumes";
    }
    catch (const std::exception &)
    {
    }
    const size_t separator = packs_root.find_last_of(L'\\');
    if (separator == std::wstring::npos)
        throw std::runtime_error("PACK_INVALID");
    const std::wstring root = packs_root.substr(0, separator);
    Bytes finalized;
    try { finalized = read_bytes02(root + L"\\var\\state\\packs-finalized", 65); }
    catch (const std::exception &) { throw std::runtime_error("PACK_INVALID"); }
    const std::string expected = loaded.id + "\n";
    if (std::string(finalized.begin(), finalized.end()) != expected || !migration_pack_volumes_absent02(loaded))
        throw std::runtime_error("PACK_INVALID");
    return "finalized-manifest-only";
}

int migrate02(const std::string &packs_text, bool apply)
{
    const std::wstring packs_root = absolute_path(packs_text);
    const Loaded02 current = load_generation02(packs_root, false);
    const std::string verification = migration_verification02(packs_root, current);
    std::ostringstream out;
    out << "{\"schema\":\"pplpak-migration-v1\",\"command\":\"migrate02\",\"generation_id\":\"" << current.id
        << "\",\"from\":\"" << current.directory_name << "\",\"verification\":\"" << verification << "\"";
    if (generation_short_name02(current.directory_name))
    {
        out << ",\"to\":\"" << current.directory_name << "\",\"result\":\"already-short\",\"applied\":false"
            << ",\"content_verified\":true,\"issue_codes\":[]}\n";
        std::cout << out.str();
        return apply ? 2 : 0;
    }
    const std::string directory_name = next_generation_directory02(packs_root);
    const std::wstring source = packs_root + L"\\generations\\" + utf8_to_wide(current.directory_name);
    const std::wstring destination = packs_root + L"\\generations\\" + utf8_to_wide(directory_name);
    if (exists(destination))
        throw std::runtime_error("MIGRATION_DIRECTORY_COLLISION");
    if (!apply)
    {
        out << ",\"to\":\"" << directory_name << "\",\"result\":\"planned\",\"applied\":false"
            << ",\"content_verified\":true,\"issue_codes\":[]}\n";
        std::cout << out.str();
        return 0;
    }
    bool renamed = false;
    bool published = false;
    try
    {
        if (!MoveFileW(long_path(source).c_str(), long_path(destination).c_str()))
            throw std::runtime_error("MIGRATION_RENAME_FAILED");
        renamed = true;
        publish_current02(packs_root, directory_name);
        published = true;
        const Loaded02 migrated = load_generation02(packs_root, false);
        if (migration_verification02(packs_root, migrated) != verification)
            throw std::runtime_error("MIGRATION_CONTENT_MISMATCH");
        if (migrated.id != current.id || migrated.directory_name != directory_name)
            throw std::runtime_error("MIGRATION_CONTENT_MISMATCH");
        out << ",\"to\":\"" << directory_name << "\",\"result\":\"migrated\",\"applied\":true"
            << ",\"content_verified\":true,\"issue_codes\":[]}\n";
        std::cout << out.str();
        return 0;
    }
    catch (...)
    {
        if (published)
            publish_current02(packs_root, current.directory_name);
        if (renamed && !MoveFileW(long_path(destination).c_str(), long_path(source).c_str()))
            throw std::runtime_error("MIGRATION_ROLLBACK_FAILED");
        throw;
    }
}

void update_group_list02(std::string &groups, uint32_t group)
{
    if (!groups.empty())
        groups += ',';
    groups += PPL02_GROUP_NAMES[group];
}

void update_json_groups02(std::ostringstream &out, const std::string &groups)
{
    out << '[';
    size_t start = 0;
    bool first = true;
    while (start < groups.size())
    {
        const size_t comma = groups.find(',', start);
        const size_t end = comma == std::string::npos ? groups.size() : comma;
        if (!first) out << ',';
        out << '"' << groups.substr(start, end - start) << '"';
        first = false;
        if (comma == std::string::npos) break;
        start = comma + 1;
    }
    out << ']';
}

int pack02(const std::string &source_text, const std::string &list_path, const std::string &packs_text,
    bool dry_run = false, bool full_rebuild = false, bool cleanup_old = false,
    bool status_only = false, bool json = false, const char *command = "pack02")
{
    const double started = wall_seconds();
    const std::wstring source_root = absolute_path(source_text);
    const std::wstring packs_root = absolute_path(packs_text);
    const Strings list = read_file_list(list_path);
    std::vector<Entry> selected;
    for (size_t i = 0; i != list.size(); ++i)
    {
        Entry entry;
        entry.path = normalize_relative(list[i]);
        if (!excluded_path(entry.path))
            selected.push_back(entry);
    }
    if (selected.size() > MAX_ENTRY_COUNT)
        throw std::runtime_error("PPLPAK02 file count exceeds 1,000,000-entry limit");
    validate_entries(selected);

    Manifest02 manifest;
    for (size_t i = 0; i != 3; ++i)
    {
        Group02 group;
        group.name = PPL02_GROUP_NAMES[i];
        manifest.groups.push_back(group);
    }
    for (size_t i = 0; i != selected.size(); ++i)
    {
        File02 file;
        file.entry = selected[i];
        file.group = assign_group02(file.entry.path);
        manifest.files.push_back(file);
    }
    std::stable_sort(manifest.files.begin(), manifest.files.end(), file02_group_less);
    for (size_t g = 0; g != 3; ++g)
    {
        Group02 &group = manifest.groups[g];
        group.first_file = g ? manifest.groups[g - 1].first_file + manifest.groups[g - 1].file_count : 0;
        uint64_t raw_offset = 0;
        for (size_t i = static_cast<size_t>(group.first_file); i != manifest.files.size() && manifest.files[i].group == g; ++i)
        {
            File02 &file = manifest.files[i];
            file.raw_offset = raw_offset;
            hash_source_file(source_root, file.entry);
            if (raw_offset > std::numeric_limits<uint64_t>::max() - file.entry.size)
                throw std::runtime_error("PPLPAK02 group raw size overflow");
            raw_offset += file.entry.size;
            ++group.file_count;
        }
        group.raw_size = raw_offset;
        if (manifest.total_raw_size > std::numeric_limits<uint64_t>::max() - raw_offset)
            throw std::runtime_error("PPLPAK02 total raw size overflow");
        manifest.total_raw_size += raw_offset;
    }

    std::string reused_groups;
    std::string rebuilt_groups;
    Loaded02 previous;
    bool have_previous = false;
    try
    {
        previous = load_generation02(packs_root);
        have_previous = true;
    }
    catch (const std::exception &)
    {
        // A missing or corrupt old current generation cannot be reused; source packing repairs it.
    }
    for (uint32_t g = 0; g != 3; ++g)
    {
        if (have_previous && !full_rebuild && group_content_equal02(previous.manifest, g, manifest))
            update_group_list02(reused_groups, g);
        else
            update_group_list02(rebuilt_groups, g);
    }

    if (dry_run || status_only)
    {
        const bool would_publish = !have_previous || full_rebuild || !rebuilt_groups.empty();
        if (json)
        {
            std::ostringstream out;
            out << "{\"schema\":\"pplpak-update-v1\",\"command\":\"" << command
                << "\",\"dry_run\":" << (dry_run ? "true" : "false")
                << ",\"status\":" << (status_only ? "true" : "false")
                << ",\"generation_id\":";
            if (have_previous) out << '"' << previous.id << '"'; else out << "null";
            out << ",\"reused_groups\":";
            update_json_groups02(out, reused_groups);
            out << ",\"rebuilt_groups\":";
            update_json_groups02(out, rebuilt_groups);
            out << ",\"full_rebuild\":" << (full_rebuild ? "true" : "false")
                << ",\"cleanup_requested\":" << (cleanup_old ? "true" : "false")
                << ",\"would_publish\":" << (would_publish ? "true" : "false") << "}\n";
            std::cout << out.str();
        }
        else
        {
            std::cout << "mode=" << command << "\nformat=PPLGEN02\n"
                << "generation_id=" << (have_previous ? previous.id : "-")
                << "\ndry_run=" << (dry_run ? "true" : "false")
                << "\nstatus=" << (status_only ? "true" : "false")
                << "\nreused_groups=" << (reused_groups.empty() ? "-" : reused_groups)
                << "\nrebuilt_groups=" << (rebuilt_groups.empty() ? "-" : rebuilt_groups)
                << "\nfull_rebuild=" << (full_rebuild ? "true" : "false")
                << "\ncleanup_requested=" << (cleanup_old ? "true" : "false")
                << "\nwould_publish=" << (would_publish ? "true" : "false")
                << "\npacks=" << packs_text << "\n";
        }
        return 0;
    }

    create_directories02(packs_root);
    create_directories02(packs_root + L"\\generations");
    char suffix[96];
    sprintf_s(suffix, sizeof(suffix), ".pplpak02-staging-%lu-%lu", static_cast<unsigned long>(GetCurrentProcessId()),
        static_cast<unsigned long>(GetTickCount()));
    const std::wstring staging = packs_root + L"\\generations\\" + utf8_to_wide(suffix);
    if (exists(staging) || !CreateDirectoryW(long_path(staging).c_str(), NULL))
        throw std::runtime_error("Cannot create unique PPLPAK02 staging directory");
    std::string id;
    std::string directory_name;
    try
    {
        for (uint32_t g = 0; g != 3; ++g)
        {
            if (have_previous && !full_rebuild && group_content_equal02(previous.manifest, g, manifest))
            {
                reuse_group02(previous, manifest, g, staging, source_root);
            }
            else
            {
                process_group02(source_root, manifest, g, staging);
            }
        }
        const Bytes manifest_data = manifest_bytes02(manifest);
        write_bytes02(staging + L"\\generation.pplm", manifest_data, true);
        id = generation_id02(manifest_data);
        Loaded02 existing_generation;
        const bool have_existing = find_existing_generation02(packs_root, manifest_data, existing_generation);
        if (have_existing)
        {
            directory_name = existing_generation.directory_name;
            validate_inventory02(existing_generation);
            verify_loaded02(existing_generation);
            remove_tree(staging);
        }
        else
        {
            directory_name = next_generation_directory02(packs_root);
            Loaded02 staged;
            staged.id = id;
            staged.directory_name = directory_name;
            staged.generation_dir = staging;
            staged.manifest = parse_manifest02(manifest_data);
            verify_loaded02(staged);
            const std::wstring final_dir = packs_root + L"\\generations\\" + utf8_to_wide(directory_name);
            if (!MoveFileW(long_path(staging).c_str(), long_path(final_dir).c_str()))
                throw std::runtime_error("Cannot atomically publish PPLPAK02 generation");
        }
        publish_current02(packs_root, directory_name);
        try
        {
            const Loaded02 published = load_generation02(packs_root);
            verify_loaded02(published);
        }
        catch (...)
        {
            if (have_previous)
                publish_current02(packs_root, previous.directory_name);
            else if (!DeleteFileW(long_path(packs_root + L"\\current").c_str()))
                throw std::runtime_error("PACK_CURRENT_ROLLBACK_FAILED");
            throw;
        }
    }
    catch (...)
    {
        if (exists(staging))
            remove_tree(staging);
        throw;
    }

    const size_t old_generations_removed = cleanup_old ? cleanup_old_generations02(packs_root, directory_name) : 0;
    if (json)
    {
        std::ostringstream out;
        out << std::fixed << std::setprecision(6)
            << "{\"schema\":\"pplpak-update-v1\",\"command\":\"" << command
            << "\",\"dry_run\":false,\"status\":false,\"generation_id\":\"" << id
            << "\",\"generation_dir_name\":\"" << directory_name << "\""
            << ",\"selected_files\":" << manifest.files.size()
            << ",\"raw_file_bytes\":" << manifest.total_raw_size
            << ",\"volume_count\":" << manifest.volumes.size()
            << ",\"volume_bytes\":" << manifest.total_volume_bytes
            << ",\"reused_groups\":";
        update_json_groups02(out, reused_groups);
        out << ",\"rebuilt_groups\":";
        update_json_groups02(out, rebuilt_groups);
        out << ",\"full_rebuild\":" << (full_rebuild ? "true" : "false")
            << ",\"deep_verification\":true,\"current_atomic_publish\":true"
            << ",\"old_generations_removed\":" << old_generations_removed
            << ",\"wall_seconds\":" << (wall_seconds() - started) << "}\n";
        std::cout << out.str();
    }
    else
    {
        std::cout << std::fixed << std::setprecision(6)
            << "mode=" << command << "\nformat=PPLGEN02\ngeneration_id=" << id
            << "\ngeneration_dir_name=" << directory_name
            << "\nselected_files=" << manifest.files.size()
            << "\nraw_file_bytes=" << manifest.total_raw_size
            << "\nvolume_count=" << manifest.volumes.size()
            << "\nvolume_bytes=" << manifest.total_volume_bytes
            << "\nmax_volume_bytes=" << manifest.max_volume_bytes
            << "\nvolume_cap_check=PASS\nstaged_verification=PASS\ncurrent_atomic_publish=PASS"
            << "\npublished_deep_verification=PASS"
            << "\nreused_groups=" << (reused_groups.empty() ? "-" : reused_groups)
            << "\nrebuilt_groups=" << (rebuilt_groups.empty() ? "-" : rebuilt_groups)
            << "\nfull_rebuild=" << (full_rebuild ? "true" : "false")
            << "\nold_generations_removed=" << old_generations_removed
            << "\nwall_seconds=" << (wall_seconds() - started)
            << "\npeak_working_set_bytes=" << peak_working_set()
            << "\npacks=" << packs_text << "\n";
    }
    return 0;
}

int verify02(const std::string &packs_text)
{
    const double started = wall_seconds();
    const Loaded02 loaded = load_generation02(absolute_path(packs_text));
    verify_loaded02(loaded);
    std::cout << std::fixed << std::setprecision(6)
        << "mode=verify02\nformat=PPLGEN02\ngeneration_id=" << loaded.id
        << "\ngeneration_identity=PASS\nper_volume_sha256=PASS\nper_file_sha256=PASS"
        << "\nfiles=" << loaded.manifest.files.size()
        << "\nvolumes=" << loaded.manifest.volumes.size()
        << "\nwall_seconds=" << (wall_seconds() - started)
        << "\npeak_working_set_bytes=" << peak_working_set() << "\n";
    return 0;
}

int check_volume02(const std::string &packs_text, const std::string &group_name, uint32_t index)
{
    const Loaded02 loaded = load_generation02(absolute_path(packs_text));
    uint32_t group = 3;
    for (uint32_t i = 0; i != 3; ++i)
        if (group_name == PPL02_GROUP_NAMES[i])
            group = i;
    if (group == 3 || index >= loaded.manifest.groups[group].volume_count)
        throw std::runtime_error("Requested PPLPAK02 volume does not exist");
    const Group02 &group_info = loaded.manifest.groups[group];
    const Volume02 &volume = loaded.manifest.volumes[static_cast<size_t>(group_info.first_volume + index)];
    const Bytes raw = decode_volume02(loaded, volume);
    std::cout << "mode=check-volume02\ngeneration_id=" << loaded.id
        << "\ngroup=" << group_name << "\nvolume_index=" << index
        << "\nindependent_decode=PASS\nvolume_sha256=PASS\nraw_bytes=" << raw.size() << "\n";
    return 0;
}

int unpack02(const std::string &packs_text, const std::string &output_text, const std::string &source_text)
{
    const double started = wall_seconds();
    const Loaded02 loaded = load_generation02(absolute_path(packs_text));
    const std::wstring output = absolute_path(output_text);
    if (exists(output))
        throw std::runtime_error("PPLPAK02 extraction destination already exists");
    wchar_t suffix[128];
    swprintf(suffix, sizeof(suffix) / sizeof(suffix[0]), L".tmp-%lu-%lu",
        static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
    const size_t slash = output.find_last_of(L'\\');
    if (slash == std::wstring::npos || slash < 2)
        throw std::runtime_error("Invalid PPLPAK02 extraction destination");
    const std::wstring temporary = output.substr(0, slash + 1) + L"." + output.substr(slash + 1) + suffix;
    if (exists(temporary) || !CreateDirectoryW(long_path(temporary).c_str(), NULL))
        throw std::runtime_error("Cannot create PPLPAK02 temporary extraction directory");

    try
    {
        for (size_t g = 0; g != loaded.manifest.groups.size(); ++g)
        {
            const Group02 &group = loaded.manifest.groups[g];
            std::vector<Entry> entries;
            entries.reserve(static_cast<size_t>(group.file_count));
            for (uint64_t i = 0; i != group.file_count; ++i)
                entries.push_back(loaded.manifest.files[static_cast<size_t>(group.first_file + i)].entry);
            ExtractionSink sink(entries, temporary);
            sink.prepare();
            for (uint64_t j = 0; j != group.volume_count; ++j)
            {
                const Volume02 &volume = loaded.manifest.volumes[static_cast<size_t>(group.first_volume + j)];
                const Bytes raw = decode_volume02(loaded, volume);
                sink.write(&raw[0], raw.size());
            }
            sink.prepare();
            if (!sink.complete())
                throw std::runtime_error("PPLPAK02 extraction group incomplete");
        }
        uint64_t compared = 0;
        const bool direct_compare = !source_text.empty();
        if (direct_compare)
        {
            std::vector<Entry> entries;
            entries.reserve(loaded.manifest.files.size());
            for (size_t i = 0; i != loaded.manifest.files.size(); ++i)
                entries.push_back(loaded.manifest.files[i].entry);
            compare_source_files(absolute_path(source_text), temporary, entries, compared);
        }
        if (!MoveFileW(long_path(temporary).c_str(), long_path(output).c_str()))
            throw std::runtime_error("Cannot atomically publish PPLPAK02 extraction");
        std::cout << std::fixed << std::setprecision(6)
            << "mode=unpack02\nformat=PPLGEN02\ngeneration_id=" << loaded.id
            << "\nfiles=" << loaded.manifest.files.size()
            << "\noutput_bytes=" << loaded.manifest.total_raw_size
            << "\nper_volume_sha256=PASS\nper_file_sha256=PASS"
            << "\nsource_byte_comparison=" << (direct_compare ? "PASS" : "NOT_REQUESTED")
            << "\ncompared_bytes=" << compared << "\natomic_publish=PASS"
            << "\nwall_seconds=" << (wall_seconds() - started)
            << "\npeak_working_set_bytes=" << peak_working_set()
            << "\noutput=" << output_text << "\n";
        return 0;
    }
    catch (...)
    {
        remove_tree(temporary);
        throw;
    }
}
