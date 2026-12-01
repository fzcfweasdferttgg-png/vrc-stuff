// Lazy standard-v1 file sets and manifest-owned range materialization.

const char *PPL02_LAZY_FEATURES[3] = { "asr-cpu", "asr-vulkan", "asr-cuda" };
const char *PPL02_ASR_WORKER_PREFIX = "native/build/asr_worker/";

bool lazy_asr_common02(const std::string &path)
{
    if (!path_prefix02(path, PPL02_ASR_WORKER_PREFIX))
        return false;
    const std::string name = path.substr(std::strlen(PPL02_ASR_WORKER_PREFIX));
    if (name.find('/') != std::string::npos)
        return false;
    return name == "asr-worker-runtime.json" || name == "PuriPulyHeartASRWorker.exe" ||
        name == "transcribe.dll" || name == "ggml.dll" || name == "ggml-base.dll" ||
        (name.compare(0, 9, "ggml-cpu-") == 0 && name.size() > 13 &&
            name.compare(name.size() - 4, 4, ".dll") == 0);
}

bool lazy_feature_path02(const std::string &path, uint32_t feature)
{
    if (feature == 0)
        return lazy_asr_common02(path);
    if (!path_prefix02(path, PPL02_ASR_WORKER_PREFIX))
        return false;
    const std::string name = path.substr(std::strlen(PPL02_ASR_WORKER_PREFIX));
    if (name.find('/') != std::string::npos)
        return false;
    if (feature == 1)
        return name == "ggml-vulkan.dll";
    return name == "ggml-cuda.dll" ||
        (name.compare(0, 9, "cublas64_") == 0 && name.size() > 13 &&
            name.compare(name.size() - 4, 4, ".dll") == 0) ||
        (name.compare(0, 11, "cublasLt64_") == 0 && name.size() > 15 &&
            name.compare(name.size() - 4, 4, ".dll") == 0);
}

bool lazy_base_path02(const File02 &file)
{
    if (file.group != 1)
        return true;
    const std::string &path = file.entry.path;
    if (!path_prefix02(path, "native/build/"))
        return true;
    return lazy_asr_common02(path);
}

std::set<std::string> lazy_paths02(const Manifest02 &manifest, int feature)
{
    std::set<std::string> selected;
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        const File02 &file = manifest.files[i];
        const bool include = feature < 0 ? lazy_base_path02(file) : lazy_feature_path02(file.entry.path, static_cast<uint32_t>(feature));
        if (include && !python_transient_path(file.entry.path))
            selected.insert(file.entry.path);
    }
    return selected;
}

std::string lazy_set_digest02(const Manifest02 &manifest, int feature)
{
    Sha256 sha;
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        const File02 &file = manifest.files[i];
        const bool include = feature < 0 ? lazy_base_path02(file) : lazy_feature_path02(file.entry.path, static_cast<uint32_t>(feature));
        if (!include || python_transient_path(file.entry.path))
            continue;
        sha.update(file.entry.path.data(), file.entry.path.size());
        const char newline = '\n';
        sha.update(&newline, 1);
    }
    return hex_digest(sha.finish());
}

std::string lazy_marker_text02(const std::string &generation, const std::string &kind,
    const std::string &digest)
{
    return generation + "\n" + kind + "\n" + digest + "\n";
}

std::wstring lazy_feature_marker02(const std::wstring &cache, int feature)
{
    if (feature < 0)
        return cache + L"\\complete.pplcache";
    return cache + L"\\backends\\" + utf8_to_wide(PPL02_LAZY_FEATURES[feature]) + L".complete";
}

std::string lazy_expected_marker02(const std::wstring &cache, const std::string &generation,
    const Manifest02 &manifest, int feature)
{
    const std::string kind = feature < 0 ? "lazy-v1" : PPL02_LAZY_FEATURES[feature];
    return lazy_marker_text02(generation, kind, lazy_set_digest02(manifest, feature));
}

void write_lazy_marker02(const std::wstring &cache, const std::string &generation,
    const Manifest02 &manifest, int feature)
{
    const std::wstring path = lazy_feature_marker02(cache, feature);
    create_directories02(path.substr(0, path.find_last_of(L'\\')));
    const std::string text = lazy_expected_marker02(cache, generation, manifest, feature);
    write_bytes02(path, Bytes(text.begin(), text.end()), true);
}

bool lazy_marker_matches02(const std::wstring &cache, const std::string &generation,
    const Manifest02 &manifest, int feature)
{
    try
    {
        const Bytes data = read_bytes02(lazy_feature_marker02(cache, feature), 256);
        const std::string expected = lazy_expected_marker02(cache, generation, manifest, feature);
        return std::string(data.begin(), data.end()) == expected;
    }
    catch (const std::exception &)
    {
        return false;
    }
}

bool lazy_feature_supported02(const Manifest02 &manifest, uint32_t feature)
{
    for (size_t i = 0; i != manifest.files.size(); ++i)
        if (lazy_feature_path02(manifest.files[i].entry.path, feature))
            return true;
    return false;
}

bool lazy_any_feature_file02(const std::wstring &payload, const Manifest02 &manifest, uint32_t feature)
{
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        const File02 &file = manifest.files[i];
        if (lazy_feature_path02(file.entry.path, feature) && exists(source_file_path(payload, file.entry.path)))
            return true;
    }
    return false;
}

void materialize_selected02(const Loaded02 &loaded, const std::wstring &destination,
    const std::set<std::string> &selected)
{
    for (size_t g = 0; g != loaded.manifest.groups.size(); ++g)
    {
        const Group02 &group = loaded.manifest.groups[g];
        std::vector<size_t> indices;
        for (uint64_t i = 0; i != group.file_count; ++i)
        {
            const size_t index = static_cast<size_t>(group.first_file + i);
            if (selected.count(loaded.manifest.files[index].entry.path))
                indices.push_back(index);
        }
        size_t current = 0;
        if (group.volume_count == 0)
        {
            for (size_t i = 0; i != indices.size(); ++i)
            {
                const File02 &file = loaded.manifest.files[indices[i]];
                if (file.entry.size)
                    throw std::runtime_error("PPLPAK02 lazy nonempty group lacks volumes");
                prepare_output_file(destination, file.entry.path);
                write_bytes02(source_file_path(destination, file.entry.path), Bytes(), true);
                Sha256 empty_sha;
                if (empty_sha.finish() != file.entry.sha256)
                    throw std::runtime_error("PPLPAK02 lazy empty-file SHA-256 mismatch");
            }
            continue;
        }
        FileWriter writer;
        Sha256 file_sha;
        bool open = false;
        uint64_t written = 0;
        for (uint64_t j = 0; j != group.volume_count; ++j)
        {
            if (current == indices.size())
                break;
            while (current != indices.size())
            {
                const File02 &file = loaded.manifest.files[indices[current]];
                if (file.entry.size)
                    break;
                prepare_output_file(destination, file.entry.path);
                write_bytes02(source_file_path(destination, file.entry.path), Bytes(), true);
                Sha256 empty_sha;
                if (empty_sha.finish() != file.entry.sha256)
                    throw std::runtime_error("PPLPAK02 lazy empty-file SHA-256 mismatch");
                ++current;
            }
            if (current == indices.size())
                break;
            const File02 &file = loaded.manifest.files[indices[current]];
            const Volume02 &volume = loaded.manifest.volumes[static_cast<size_t>(group.first_volume + j)];
            const uint64_t file_end = file.raw_offset + file.entry.size;
            const uint64_t volume_end = volume.raw_offset + volume.raw_size;
            if (file.raw_offset >= volume_end)
                continue;
            if (file_end <= volume.raw_offset)
                throw std::runtime_error("PPLPAK02 lazy range ordering failure");
            const Bytes raw = decode_volume02(loaded, volume);
            while (current != indices.size())
            {
                const File02 &current_file = loaded.manifest.files[indices[current]];
                const uint64_t current_end = current_file.raw_offset + current_file.entry.size;
                if (current_file.raw_offset >= volume_end)
                    break;
                if (current_end <= volume.raw_offset)
                    throw std::runtime_error("PPLPAK02 lazy selected range was not covered");
                if (!open)
                {
                    prepare_output_file(destination, current_file.entry.path);
                    writer.open_new(source_file_path(destination, current_file.entry.path));
                    file_sha.reset();
                    written = 0;
                    open = true;
                }
                const uint64_t start = std::max(current_file.raw_offset, volume.raw_offset);
                const uint64_t end = std::min(current_end, volume_end);
                if (end <= start)
                    throw std::runtime_error("PPLPAK02 lazy empty overlap");
                const size_t offset = static_cast<size_t>(start - volume.raw_offset);
                const size_t size = static_cast<size_t>(end - start);
                if (offset > raw.size() || size > raw.size() - offset)
                    throw std::runtime_error("PPLPAK02 lazy volume slice exceeds decoded bytes");
                writer.write(&raw[offset], size);
                file_sha.update(&raw[offset], size);
                written += size;
                if (written == current_file.entry.size)
                {
                    writer.flush();
                    writer.close();
                    if (file_sha.finish() != current_file.entry.sha256)
                        throw std::runtime_error("PPLPAK02 lazy per-file SHA-256 mismatch: " + current_file.entry.path);
                    open = false;
                    ++current;
                    while (current != indices.size())
                    {
                        const File02 &empty = loaded.manifest.files[indices[current]];
                        if (empty.entry.size)
                            break;
                        prepare_output_file(destination, empty.entry.path);
                        write_bytes02(source_file_path(destination, empty.entry.path), Bytes(), true);
                        Sha256 empty_sha;
                        if (empty_sha.finish() != empty.entry.sha256)
                            throw std::runtime_error("PPLPAK02 lazy empty-file SHA-256 mismatch");
                        ++current;
                    }
                }
                else if (written > current_file.entry.size)
                    throw std::runtime_error("PPLPAK02 lazy file exceeds manifest size: " + current_file.entry.path);
                if (open)
                    break;
            }
        }
        if (open || current != indices.size())
            throw std::runtime_error("PPLPAK02 lazy selected file extraction incomplete");
    }
}
