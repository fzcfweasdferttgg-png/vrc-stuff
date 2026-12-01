// Standard-v1 direct state transitions with staged, journaled publication.

enum LazyBaseCondition02
{
    LAZY_BASE_MISSING02,
    LAZY_BASE_VALID02,
    LAZY_BASE_INCOMPLETE02
};

LazyBaseCondition02 lazy_base_condition02(const std::wstring &cache, const Loaded02 &loaded)
{
    if (!exists(cache))
        return LAZY_BASE_MISSING02;
    if (!exists(state_path02(cache, "complete.pplcache")))
        return LAZY_BASE_INCOMPLETE02;
    const Bytes complete = read_bytes02(state_path02(cache, "complete.pplcache"), 256);
    const std::string actual(complete.begin(), complete.end());
    if (actual == loaded.id + "\npython,disk,sources\n")
    {
        bool required[3] = { true, true, true };
        bool unexpected = false;
        std::string health[3];
        if (check_standard_tree02(state_path02(cache, "payload"), loaded.manifest, true, required, health, unexpected) && !unexpected)
            return LAZY_BASE_VALID02;
        throw std::runtime_error("CACHE_INVALID");
    }
    if (actual != lazy_expected_marker02(cache, loaded.id, loaded.manifest, -1))
    {
        if (actual.find(loaded.id + "\n") == 0)
            throw std::runtime_error("CACHE_INVALID");
        throw std::runtime_error("CACHE_GENERATION_MISMATCH");
    }
    bool unexpected = false;
    std::string health[3];
    const bool base_ok = check_lazy_base02(state_path02(cache, "payload"), loaded.manifest, true, health, unexpected);
    if (!base_ok || unexpected)
    {
        for (size_t i = 0; i != loaded.manifest.files.size(); ++i)
        {
            const File02 &file = loaded.manifest.files[i];
            if (lazy_base_path02(file) && !python_transient_path(file.entry.path) &&
                !exists(source_file_path(state_path02(cache, "payload"), file.entry.path)))
                return LAZY_BASE_INCOMPLETE02;
        }
        throw std::runtime_error("CACHE_INVALID");
    }
    if (lazy_feature_supported02(loaded.manifest, 0))
    {
        if (!lazy_marker_matches02(cache, loaded.id, loaded.manifest, 0))
        {
            if (exists(lazy_feature_marker02(cache, 0)))
                throw std::runtime_error("CACHE_INVALID");
            return LAZY_BASE_INCOMPLETE02;
        }
        if (!check_lazy_feature02(state_path02(cache, "payload"), loaded.manifest, true, 0))
            throw std::runtime_error("CACHE_INVALID");
    }
    return LAZY_BASE_VALID02;
}

void rollback_standard_moves02(const std::wstring &from_root, const std::wstring &to_root,
    const std::vector<std::string> &moved)
{
    for (size_t i = moved.size(); i != 0; --i)
    {
        const std::string &path = moved[i - 1];
        const std::wstring source = source_file_path(from_root, path);
        const std::wstring destination = source_file_path(to_root, path);
        if (exists(source))
        {
            prepare_output_file(to_root, path);
            MoveFileW(long_path(source).c_str(), long_path(destination).c_str());
        }
    }
}

void retire_standard02(const std::wstring &root, const Manifest02 &manifest, const std::wstring &retired)
{
    create_directories02(retired);
    std::vector<std::string> moved;
    try
    {
        for (size_t i = 0; i != manifest.files.size(); ++i)
        {
            const std::string &path = manifest.files[i].entry.path;
            if (protected_standard02(path))
                continue;
            const std::wstring source = source_file_path(root, path);
            if (!exists(source))
            {
                if (python_transient_path(path))
                    continue;
                throw std::runtime_error("PAYLOAD_INVALID");
            }
            prepare_output_file(retired, path);
            if (!MoveFileW(long_path(source).c_str(), long_path(source_file_path(retired, path)).c_str()))
                throw std::runtime_error("Cannot retire standard payload path");
            moved.push_back(path);
        }
    }
    catch (...)
    {
        rollback_standard_moves02(retired, root, moved);
        throw;
    }
}

void restore_retired_standard02(const std::wstring &root, const Manifest02 &manifest,
    const std::wstring &retired)
{
    if (!exists(retired))
        return;
    std::vector<std::string> paths;
    for (size_t i = 0; i != manifest.files.size(); ++i)
        if (!protected_standard02(manifest.files[i].entry.path))
            paths.push_back(manifest.files[i].entry.path);
    rollback_standard_moves02(retired, root, paths);
}

std::vector<bool> preflight_standard02(const std::wstring &root, const Manifest02 &manifest,
    bool development_payload)
{
    bool required[3] = { true, true, true };
    std::string health[3];
    bool unexpected = false;
    (void)check_standard_tree02(root, manifest, false, required, health, unexpected);
    if (unexpected)
        throw std::runtime_error("PAYLOAD_UNOWNED_FILE");
    std::vector<bool> skip(manifest.files.size(), false);
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        const File02 &file = manifest.files[i];
        if (python_transient_path(file.entry.path))
        {
            skip[i] = true;
            continue;
        }
        const std::wstring destination = source_file_path(root, file.entry.path);
        if (!exists(destination))
            continue;
        if (!protected_standard02(file.entry.path) && !development_payload)
            throw std::runtime_error("PAYLOAD_ALREADY_EXISTS");
        Entry actual;
        actual.path = file.entry.path;
        hash_source_file(root, actual);
        if (actual.sha256 != file.entry.sha256)
            throw std::runtime_error("PAYLOAD_ALREADY_EXISTS");
        skip[i] = true;
    }
    return skip;
}

void publish_standard02(const std::wstring &root, const Manifest02 &manifest, const std::wstring &staging,
    const std::vector<bool> &skip, std::vector<std::string> &moved)
{
    try
    {
        for (size_t i = 0; i != manifest.files.size(); ++i)
        {
            if (skip[i])
                continue;
            const std::string &path = manifest.files[i].entry.path;
            const std::wstring source = source_file_path(staging, path);
            prepare_output_file(root, path);
            if (!MoveFileW(long_path(source).c_str(), long_path(source_file_path(root, path)).c_str()))
                throw std::runtime_error("Cannot publish standard payload path");
            moved.push_back(path);
        }
    }
    catch (...)
    {
        rollback_standard_moves02(root, staging, moved);
        throw;
    }
}

void verify_standard_root_payload02(const std::wstring &root, const Manifest02 &manifest)
{
    bool required[3] = { true, true, true };
    std::string health[3];
    bool unexpected = false;
    const bool ok = check_standard_tree02(root, manifest, true, required, health, unexpected);
    if (unexpected)
        throw std::runtime_error("PAYLOAD_UNOWNED_FILE");
    if (!ok)
        throw std::runtime_error("PAYLOAD_INVALID");
}

bool standard_issue02(const StateReport02 &report, const char *issue)
{
    return std::find(report.issues.begin(), report.issues.end(), issue) != report.issues.end();
}

void require_standard_development02(const StateReport02 &current)
{
    if (current.selected != "development" || !current.can_launch || current.dirty != 0)
        throw std::runtime_error("DEVELOPMENT_DIRTY");
}

void require_standard_ready02(const StateReport02 &current, bool repair_cache = false)
{
    if (current.selected != "ready" || current.observed != "ready")
    {
        if (standard_issue02(current, "PAYLOAD_UNOWNED_FILE"))
            throw std::runtime_error("PAYLOAD_UNOWNED_FILE");
        if (repair_cache && standard_issue02(current, "CACHE_GENERATION_MISMATCH"))
            throw std::runtime_error("CACHE_GENERATION_MISMATCH");
        throw std::runtime_error("PAYLOAD_INVALID");
    }
    for (size_t i = 0; i != current.issues.size(); ++i)
        if (current.issues[i] != "TRANSITION_INTERRUPTED" &&
            !(repair_cache && (current.issues[i] == "CACHE_INVALID" || current.issues[i] == "BACKEND_UNVERIFIED")))
            throw std::runtime_error(current.issues[i]);
}

enum StandardCacheCondition02
{
    STANDARD_CACHE_MISSING02,
    STANDARD_CACHE_VALID02,
    STANDARD_CACHE_INCOMPLETE02
};

StandardCacheCondition02 standard_cache_condition02(const std::wstring &cache,
    const Manifest02 &manifest, const std::string &completion)
{
    if (!exists(cache))
        return STANDARD_CACHE_MISSING02;
    WIN32_FILE_ATTRIBUTE_DATA cache_info;
    if (!GetFileAttributesExW(long_path(cache).c_str(), GetFileExInfoStandard, &cache_info) ||
        !(cache_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
        (cache_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT))
        throw std::runtime_error("CACHE_INVALID");

    const std::wstring marker = cache + L"\\complete.pplcache";
    bool incomplete = !exists(marker);
    if (!incomplete)
    {
        Bytes complete;
        try { complete = read_bytes02(marker, 128); }
        catch (const std::exception &) { throw std::runtime_error("CACHE_INVALID"); }
        if (std::string(complete.begin(), complete.end()) != completion)
            throw std::runtime_error("CACHE_GENERATION_MISMATCH");
    }

    bool required[3] = { true, true, true };
    for (size_t g = 0; g != 3; ++g)
    {
        const Group02 &group = manifest.groups[g];
        for (uint64_t i = 0; i != group.file_count; ++i)
        {
            File02 file = manifest.files[static_cast<size_t>(group.first_file + i)];
            if (python_transient_path(file.entry.path))
                continue;
            const std::wstring path = source_file_path(cache + L"\\payload", file.entry.path);
            WIN32_FILE_ATTRIBUTE_DATA info;
            if (!GetFileAttributesExW(long_path(path).c_str(), GetFileExInfoStandard, &info))
            {
                incomplete = true;
                continue;
            }
            const uint64_t actual_size = (static_cast<uint64_t>(info.nFileSizeHigh) << 32) | info.nFileSizeLow;
            if ((info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) ||
                actual_size != file.entry.size)
                throw std::runtime_error("CACHE_INVALID");
            const Bytes expected_hash = file.entry.sha256;
            hash_source_file(cache + L"\\payload", file.entry);
            if (file.entry.sha256 != expected_hash)
                throw std::runtime_error("CACHE_INVALID");
        }
    }
    bool unexpected = false;
    std::string health[3];
    (void)check_standard_tree02(cache + L"\\payload", manifest, false, required, health, unexpected);
    if (unexpected)
        throw std::runtime_error("CACHE_INVALID");
    return incomplete ? STANDARD_CACHE_INCOMPLETE02 : STANDARD_CACHE_VALID02;
}

void require_production_standard02(const std::wstring &root)
{
    wchar_t module_buffer[32768];
    const DWORD module_length = GetModuleFileNameW(NULL, module_buffer,
        static_cast<DWORD>(sizeof(module_buffer) / sizeof(module_buffer[0])));
    if (!module_length || module_length >= sizeof(module_buffer) / sizeof(module_buffer[0]))
        throw std::runtime_error("PRODUCTION_TOOL_REQUIRED");
    const std::wstring module(module_buffer, module_length);
    const std::wstring expected = state_path02(root, "tools/portable_runtime.exe");
    try
    {
        if (canonical_file_state02(module) != canonical_file_state02(expected))
            throw std::runtime_error("PRODUCTION_TOOL_REQUIRED");
    }
    catch (const std::exception &error)
    {
        if (std::string(error.what()) == "PRODUCTION_TOOL_REQUIRED")
            throw;
        throw std::runtime_error("PRODUCTION_TOOL_REQUIRED");
    }

    const Loaded02 loaded = load_generation02(state_path02(root, "packs"), false);
    std::set<std::string> owned;
    for (size_t i = 0; i != loaded.manifest.files.size(); ++i)
        owned.insert(loaded.manifest.files[i].entry.path);
    const char *required[] = {
        "start.exe", "start.cs", "tools/portable_runtime.exe",
        "runtime/python/python.exe", "runtime/python/pythonw.exe",
        "runtime/python/python3.dll", "runtime/python/python314.dll",
        "runtime/python/vcruntime140.dll", "runtime/python/vcruntime140_1.dll",
        "runtime/python/python314.zip", "runtime/python/python314._pth",
        "runtime/python/cached_source_bootstrap.py", "runtime/python/portable_bootstrap.py"
    };
    for (size_t i = 0; i != sizeof(required) / sizeof(required[0]); ++i)
    {
        const std::string path = required[i];
        WIN32_FILE_ATTRIBUTE_DATA info;
        if (!owned.count(path) || !protected_standard02(path) ||
            !GetFileAttributesExW(long_path(source_file_path(root, path)).c_str(), GetFileExInfoStandard, &info) ||
            (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)))
            throw std::runtime_error("PRODUCTION_LAYOUT_INVALID");
    }
    if (read_mode02(root).empty())
        throw std::runtime_error("PRODUCTION_LAYOUT_INVALID");
}

size_t delete_standard_pack_volumes02(const Loaded02 &loaded)
{
    size_t deleted = 0;
    for (size_t i = 0; i != loaded.manifest.volumes.size(); ++i)
    {
        const Volume02 &volume = loaded.manifest.volumes[i];
        const std::wstring path = volume_path02(loaded.generation_dir, PPL02_GROUP_NAMES[volume.group], volume.index);
        if (!DeleteFileW(long_path(path).c_str()))
        {
            char name[64];
            sprintf_s(name, sizeof(name), "v%06u.pplv", static_cast<unsigned int>(volume.index));
            throw std::runtime_error("PACK_VOLUME_DELETE_FAILED: packs/generations/" + loaded.id + "/" +
                PPL02_GROUP_NAMES[volume.group] + "/" + name);
        }
        ++deleted;
    }
    return deleted;
}

void mark_standard_packs_finalized02(const std::wstring &root, const std::string &generation)
{
    const std::string finalized = generation + "\n";
    replace_file_state02(state_path02(root, "var/state/packs-finalized"),
        Bytes(finalized.begin(), finalized.end()));
}

bool standard_generation_directory02(const std::wstring &name)
{
    if (name.size() != 64)
        return false;
    for (size_t i = 0; i != name.size(); ++i)
        if (!((name[i] >= L'0' && name[i] <= L'9') || (name[i] >= L'a' && name[i] <= L'f')))
            return false;
    return true;
}

void stage_standard_runtime_caches02(const std::wstring &root, const std::wstring &staging)
{
    const std::wstring cache_root = state_path02(root, "var/cache/portable_runtime");
    if (!exists(cache_root))
        return;
    WIN32_FILE_ATTRIBUTE_DATA root_info;
    if (!GetFileAttributesExW(long_path(cache_root).c_str(), GetFileExInfoStandard, &root_info) ||
        !(root_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
        (root_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT))
        throw std::runtime_error("CACHE_INVALID");
    WIN32_FIND_DATAW data;
    HANDLE find = FindFirstFileW(long_path(cache_root + L"\\*").c_str(), &data);
    if (find == INVALID_HANDLE_VALUE)
        throw std::runtime_error("CACHE_INVALID");
    try
    {
        do
        {
            if (!std::wcscmp(data.cFileName, L".") || !std::wcscmp(data.cFileName, L"..") ||
                !std::wcscmp(data.cFileName, L"transitions") || !standard_generation_directory02(data.cFileName))
                continue;
            if (!(data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) ||
                (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT))
                throw std::runtime_error("CACHE_INVALID");
            const std::wstring retired_root = staging + L"\\retired-runtime-cache";
            create_directories02(retired_root);
            const std::wstring source = cache_root + L"\\" + data.cFileName;
            const std::wstring destination = retired_root + L"\\" + data.cFileName;
            if (!MoveFileW(long_path(source).c_str(), long_path(destination).c_str()))
                throw std::runtime_error("CACHE_RETIRE_FAILED");
        } while (FindNextFileW(find, &data));
    }
    catch (...)
    {
        FindClose(find);
        throw;
    }
    FindClose(find);
}

void require_standard_ordinary_launch02(const std::wstring &root)
{
    if (!ordinary_launch_ready02(root))
        throw std::runtime_error("PAYLOAD_INCOMPLETE");
}

int transition_standard02_impl(const std::wstring &root, const std::string &target, bool fixture, bool confirmed,
    bool production, PortableOperationLog02 &operation)
{
    if (fixture == production)
        throw std::runtime_error("Standard transitions require exactly one of --fixture or --production");
    if (production)
        require_production_standard02(root);
    StateMutex02 lock(root);
    if (exists(state_path02(root, "var/state/transition.json")))
        throw std::runtime_error("TRANSITION_INTERRUPTED");
    const std::string selected = read_mode02(root);
    const bool supported =
        (selected == "development" && (target == "ready" || target == "hybrid" || target == "unpacked")) ||
        (selected == "ready" && (target == "ready" || target == "hybrid" ||
            target == "development" || target == "unpacked")) ||
        (selected == "hybrid" && (target == "ready" || target == "hybrid"));
    if (!supported)
        throw std::runtime_error("UNSUPPORTED_TRANSITION");
    const bool destructive = target == "unpacked" ||
        (selected == "development" && (target == "ready" || target == "hybrid"));
    if (destructive && !confirmed)
        throw std::runtime_error("CONFIRMATION_REQUIRED");

    bool publication_started = false;
    size_t volumes_deleted = 0;
    operation.set_phase("verifying");
    write_journal02(root, target, "verifying", "");
    try
    {
        const Loaded02 loaded = load_generation02(state_path02(root, "packs"));
        operation.set_generation(loaded.id);
        verify_loaded02(loaded);
        operation.set_phase("verified");
        write_journal02(root, target, "verified", loaded.id);
        const std::wstring transitions = state_path02(root, "var/cache/portable_runtime/transitions");
        create_directories02(transitions);
        char suffix[96];
        sprintf_s(suffix, sizeof(suffix), "standard-%s-%lu-%lu", target.c_str(),
            static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
        const std::wstring staging = transitions + L"\\" + utf8_to_wide(suffix);
        if (!CreateDirectoryW(long_path(staging).c_str(), NULL))
            throw std::runtime_error("Cannot create standard transition staging");
        const StateReport02 current = collect_standard02(root, true);

        if (target == "ready" && selected == "development")
        {
            require_standard_development02(current);
            operation.set_phase("publishing");
            write_journal02(root, target, "publishing", loaded.id);
            publication_started = true;
            const std::wstring retired = staging + L"\\old-payload";
            try
            {
                retire_standard02(root, loaded.manifest, retired);
                write_mode02(root, "ready");
            }
            catch (...)
            {
                restore_retired_standard02(root, loaded.manifest, retired);
                throw;
            }
            remove_tree(retired);
            remove_tree(staging);
        }
        else if (target == "ready")
        {
            if (selected == "ready")
                require_standard_ready02(current, true);
            else
            {
                if (standard_issue02(current, "PAYLOAD_UNOWNED_FILE"))
                    throw std::runtime_error("PAYLOAD_UNOWNED_FILE");
                if (standard_issue02(current, "PAYLOAD_INVALID"))
                    throw std::runtime_error("PAYLOAD_INVALID");
            }
            const std::wstring final_cache = state_path02(root, "var/cache/portable_runtime/" + loaded.id);
            const LazyBaseCondition02 condition = lazy_base_condition02(final_cache, loaded);
            if (condition == LAZY_BASE_VALID02)
                remove_tree(staging);
            else
            {
                create_directories02(staging + L"\\payload");
                materialize_selected02(loaded, staging + L"\\payload", lazy_paths02(loaded.manifest, -1));
                write_lazy_marker02(staging, loaded.id, loaded.manifest, -1);
                write_lazy_marker02(staging, loaded.id, loaded.manifest, 0);
                bool unexpected = false;
                std::string health[3];
                if (!check_lazy_base02(staging + L"\\payload", loaded.manifest, true, health, unexpected) || unexpected ||
                    (lazy_feature_supported02(loaded.manifest, 0) &&
                        !check_lazy_feature02(staging + L"\\payload", loaded.manifest, true, 0)))
                    throw std::runtime_error("CACHE_INVALID");
                operation.set_phase("publishing");
                write_journal02(root, target, "publishing", loaded.id);
                publication_started = true;
                if (condition == LAZY_BASE_INCOMPLETE02)
                {
                    const std::wstring retired = staging + L"-old";
                    if (!MoveFileW(long_path(final_cache).c_str(), long_path(retired).c_str()))
                        throw std::runtime_error("Cannot stage incomplete lazy Compact cache");
                    try
                    {
                        if (!MoveFileW(long_path(staging).c_str(), long_path(final_cache).c_str()))
                            throw std::runtime_error("Cannot repair lazy Compact cache");
                    }
                    catch (...)
                    {
                        MoveFileW(long_path(retired).c_str(), long_path(final_cache).c_str());
                        throw;
                    }
                    remove_tree(retired);
                }
                else if (!MoveFileW(long_path(staging).c_str(), long_path(final_cache).c_str()))
                    throw std::runtime_error("Cannot publish lazy Compact cache");
            }
            remove_tree(staging);
        }
        else if (target == "hybrid")
        {
            if (selected == "development")
                require_standard_development02(current);
            else if (selected == "ready")
                require_standard_ready02(current, true);
            else
            {
                if (standard_issue02(current, "PAYLOAD_UNOWNED_FILE"))
                    throw std::runtime_error("PAYLOAD_UNOWNED_FILE");
                if (standard_issue02(current, "PAYLOAD_INVALID"))
                    throw std::runtime_error("PAYLOAD_INVALID");
            }

            const std::string completion = loaded.id + "\npython,disk,sources\n";
            const std::wstring final_cache = state_path02(root, "var/cache/portable_runtime/" + loaded.id);
            StandardCacheCondition02 cache_condition;
            if (current.cache_mode == "lazy")
            {
                if (lazy_base_condition02(final_cache, loaded) != LAZY_BASE_VALID02)
                    throw std::runtime_error("CACHE_INVALID");
                cache_condition = STANDARD_CACHE_VALID02;
            }
            else
                cache_condition = standard_cache_condition02(final_cache, loaded.manifest, completion);
            if (cache_condition == STANDARD_CACHE_VALID02)
                remove_tree(staging);
            else
            {
                bool required[3] = { true, true, true };
                create_directories02(staging + L"\\payload");
                materialize_groups02(loaded, staging + L"\\payload", required);
                write_bytes02(staging + L"\\complete.pplcache", Bytes(completion.begin(), completion.end()), true);
                operation.set_phase("publishing");
                write_journal02(root, target, "publishing", loaded.id);
                publication_started = true;
                if (cache_condition == STANDARD_CACHE_INCOMPLETE02)
                {
                    const std::wstring retired = staging + L"-old";
                    if (!MoveFileW(long_path(final_cache).c_str(), long_path(retired).c_str()))
                        throw std::runtime_error("Cannot stage incomplete standard Compact cache");
                    try
                    {
                        if (!MoveFileW(long_path(staging).c_str(), long_path(final_cache).c_str()))
                            throw std::runtime_error("Cannot repair standard Compact cache");
                    }
                    catch (...)
                    {
                        MoveFileW(long_path(retired).c_str(), long_path(final_cache).c_str());
                        throw;
                    }
                    remove_tree(retired);
                }
                else if (!MoveFileW(long_path(staging).c_str(), long_path(final_cache).c_str()))
                    throw std::runtime_error("Cannot publish standard Compact cache");
            }

            if (selected != "hybrid")
            {
                if (!publication_started)
                {
                    operation.set_phase("publishing");
                    write_journal02(root, target, "publishing", loaded.id);
                    publication_started = true;
                }
                if (selected == "development")
                {
                    const std::wstring retired = staging + L"\\old-payload";
                    try
                    {
                        retire_standard02(root, loaded.manifest, retired);
                        write_mode02(root, target == "hybrid" ? "hybrid" : "ready");
                    }
                    catch (...)
                    {
                        restore_retired_standard02(root, loaded.manifest, retired);
                        throw;
                    }
                    remove_tree(retired);
                }
                else
                    write_mode02(root, target == "hybrid" ? "hybrid" : "ready");
            }
            remove_tree(staging);
        }
        else if (target == "development")
        {
            require_standard_ready02(current);
            bool required[3] = { true, true, true };
            materialize_groups02(loaded, staging, required);
            const std::vector<bool> skip = preflight_standard02(root, loaded.manifest, false);
            operation.set_phase("publishing");
            write_journal02(root, target, "publishing", loaded.id);
            publication_started = true;
            std::vector<std::string> moved;
            try
            {
                publish_standard02(root, loaded.manifest, staging, skip, moved);
                verify_standard_root_payload02(root, loaded.manifest);
                write_mode02(root, "development");
            }
            catch (...)
            {
                rollback_standard_moves02(root, staging, moved);
                throw;
            }
            remove_tree(staging);
        }
        else
        {
            if (selected == "development")
                require_standard_development02(current);
            else
                require_standard_ready02(current);
            bool required[3] = { true, true, true };
            if (selected == "ready")
                materialize_groups02(loaded, staging, required);
            const std::vector<bool> skip = preflight_standard02(root, loaded.manifest, selected == "development");
            operation.set_phase("publishing");
            write_journal02(root, target, "publishing", loaded.id);
            publication_started = true;
            const char *test_delay = fixture ? std::getenv("PPLPAK02_TEST_PUBLISH_DELAY_MS") : NULL;
            if (test_delay)
                Sleep(std::min<DWORD>(10000, static_cast<DWORD>(std::strtoul(test_delay, NULL, 10))));
            std::vector<std::string> moved;
            try
            {
                publish_standard02(root, loaded.manifest, staging, skip, moved);
                verify_standard_root_payload02(root, loaded.manifest);
                require_standard_ordinary_launch02(root);
            }
            catch (...)
            {
                rollback_standard_moves02(root, staging, moved);
                throw;
            }

            // Keep the source mode selected until the fully verified payload has
            // made the active archives unnecessary. A deletion failure therefore
            // leaves an interrupted source state, never a healthy terminal state.
            operation.set_phase("finalizing");
            write_journal02(root, target, "finalizing", loaded.id);
            stage_standard_runtime_caches02(root, staging);
            volumes_deleted = delete_standard_pack_volumes02(loaded);
            mark_standard_packs_finalized02(root, loaded.id);
            write_mode02(root, "unpacked");
        }
        if (!DeleteFileW(long_path(state_path02(root, "var/state/transition.json")).c_str()))
            throw std::runtime_error("TRANSITION_JOURNAL_REMOVE_FAILED");
        if (target == "unpacked")
            remove_tree(staging);
    }
    catch (...)
    {
        if (!publication_started &&
            !DeleteFileW(long_path(state_path02(root, "var/state/transition.json")).c_str()))
            throw std::runtime_error("TRANSITION_JOURNAL_REMOVE_FAILED");
        throw;
    }
    operation.set_phase("complete");
    std::ostringstream summary;
    summary << "transition=PASS; layout=standard-v1; target=" << target;
    if (target == "unpacked")
        summary << "; volumes_deleted=" << volumes_deleted;
    operation.success(summary.str());
    std::cout << "transition=PASS\nlayout=standard-v1\ntarget=" << target << "\n";
    if (target == "unpacked")
        std::cout << "volumes_deleted=" << volumes_deleted << "\n";
    return 0;
}

int transition_standard02(const std::wstring &root, const std::string &target, bool fixture, bool confirmed,
    bool production = false)
{
    std::vector<std::string> arguments;
    arguments.push_back("transition-standard");
    arguments.push_back("<root>");
    arguments.push_back(target);
    if (fixture) arguments.push_back("--fixture");
    if (production) arguments.push_back("--production");
    if (confirmed) arguments.push_back("--yes");
    PortableOperationLog02 operation(root, "transition-standard", target, arguments, fixture);
    try
    {
        return transition_standard02_impl(root, target, fixture, confirmed, production, operation);
    }
    catch (const std::exception &error)
    {
        operation.failure(error.what());
        throw;
    }
}

// Recovery for an intermediate Unpacked produced by an older adapter. New
// Development/Ready -> Unpacked transitions perform these steps themselves.
int finalize_standard02_impl(const std::wstring &root, bool delete_packs, bool fixture, bool confirmed,
    bool production, PortableOperationLog02 &operation)
{
    if (fixture == production)
        throw std::runtime_error("Standard finalization requires exactly one of --fixture or --production");
    if (production)
        require_production_standard02(root);
    if (!delete_packs || !confirmed)
        throw std::runtime_error("Standard finalization requires --delete-packs and --yes");
    StateMutex02 lock(root);
    if (exists(state_path02(root, "var/state/transition.json")))
        throw std::runtime_error("TRANSITION_INTERRUPTED");
    if (read_mode02(root) != "unpacked")
        throw std::runtime_error("UNSUPPORTED_FINALIZE_STATE");

    operation.set_phase("verifying");
    const StateReport02 current = collect_standard02(root, true);
    if (!current.issues.empty())
        throw std::runtime_error(current.issues[0]);
    if (current.selected != "unpacked" || current.observed != "unpacked" || !current.can_launch)
        throw std::runtime_error("PAYLOAD_INVALID");
    const Loaded02 loaded = load_generation02(state_path02(root, "packs"));
    operation.set_generation(loaded.id);
    verify_standard_root_payload02(root, loaded.manifest);
    require_standard_ordinary_launch02(root);

    const std::wstring transitions = state_path02(root, "var/cache/portable_runtime/transitions");
    create_directories02(transitions);
    char suffix[96];
    sprintf_s(suffix, sizeof(suffix), "standard-finalize-%lu-%lu",
        static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
    const std::wstring staging = transitions + L"\\" + utf8_to_wide(suffix);
    if (!CreateDirectoryW(long_path(staging).c_str(), NULL))
        throw std::runtime_error("Cannot create standard finalization staging");
    operation.set_phase("finalizing");
    write_journal02(root, "unpacked", "finalizing", loaded.id);
    stage_standard_runtime_caches02(root, staging);
    const size_t deleted = delete_standard_pack_volumes02(loaded);
    mark_standard_packs_finalized02(root, loaded.id);
    if (!DeleteFileW(long_path(state_path02(root, "var/state/transition.json")).c_str()))
        throw std::runtime_error("TRANSITION_JOURNAL_REMOVE_FAILED");
    remove_tree(staging);
    operation.set_phase("complete");
    std::ostringstream summary;
    summary << "finalize=PASS; layout=standard-v1; target=unpacked; volumes_deleted=" << deleted
        << "; generation_id=" << loaded.id;
    operation.success(summary.str());
    std::cout << "finalize=PASS\nlayout=standard-v1\ntarget=unpacked\nvolumes_deleted=" << deleted
        << "\ngeneration_id=" << loaded.id << "\n";
    return 0;
}

int finalize_standard02(const std::wstring &root, bool delete_packs, bool fixture, bool confirmed,
    bool production = false)
{
    std::vector<std::string> arguments;
    arguments.push_back("finalize-standard");
    arguments.push_back("<root>");
    if (delete_packs) arguments.push_back("--delete-packs");
    if (fixture) arguments.push_back("--fixture");
    if (production) arguments.push_back("--production");
    if (confirmed) arguments.push_back("--yes");
    PortableOperationLog02 operation(root, "finalize-standard", "unpacked", arguments, fixture);
    try
    {
        return finalize_standard02_impl(root, delete_packs, fixture, confirmed, production, operation);
    }
    catch (const std::exception &error)
    {
        operation.failure(error.what());
        throw;
    }
}
