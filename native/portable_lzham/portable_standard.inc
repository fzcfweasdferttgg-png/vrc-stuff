// Standard-v1 production-root status and verification adapter.

bool standard_prefix02(const std::string &path, const char *prefix)
{
    const size_t length = std::strlen(prefix);
    return path.size() >= length && path.compare(0, length, prefix) == 0;
}

bool protected_standard02(const std::string &path)
{
    if (path == "start.exe" || path == "start.cs" || path == "README.md" || path == "LICENSE" ||
        path == "scripts/portable_lzham.ps1" ||
        path == "runtime/python/python.exe" || path == "runtime/python/pythonw.exe" ||
        path == "runtime/python/python314.dll" || path == "runtime/python/python3.dll" ||
        path == "runtime/python/vcruntime140.dll" || path == "runtime/python/vcruntime140_1.dll" ||
        path == "runtime/python/python314.zip" || path == "runtime/python/python314._pth" ||
        path == "runtime/python/cached_source_bootstrap.py" ||
        path == "runtime/python/portable_bootstrap.py")
        return true;
    if (standard_prefix02(path, "tools/") || standard_prefix02(path, "bootstrap/") ||
        standard_prefix02(path, "native/portable_lzham/") ||
        standard_prefix02(path, "native/third_party/lzham/"))
        return true;
    if (standard_prefix02(path, "docs/prompts/"))
        return false;
    return standard_prefix02(path, "docs/");
}

bool standard_suffix02(const std::string &path, const char *suffix)
{
    const size_t length = std::strlen(suffix);
    return path.size() >= length && path.compare(path.size() - length, length, suffix) == 0;
}

bool canonical_text_standard02(const std::string &path)
{
    // Git may translate these known source/document formats on checkout. Never
    // infer text from content: executable and archive bytes remain strict.
    const char *suffixes[] = { ".md", ".txt", ".py", "._pth", ".ps1", ".cs", ".cpp", ".h", ".inc" };
    for (size_t i = 0; i != sizeof(suffixes) / sizeof(suffixes[0]); ++i)
        if (standard_suffix02(path, suffixes[i]))
            return true;
    return path == "LICENSE" || standard_suffix02(path, "/LICENSE");
}

bool standard_size_matches02(uint64_t actual, uint64_t expected, bool canonical_text)
{
    if (!canonical_text)
        return actual == expected;
    // Text may legitimately shrink or grow during CRLF conversion. The
    // canonical hash below is authoritative for these known text formats.
    return actual != 0 || expected == 0;
}

bool standard_hash_matches02(const std::wstring &root, const Entry &expected)
{
    Entry actual;
    actual.path = expected.path;
    hash_source_file(root, actual);
    if (actual.size == expected.size && actual.sha256 == expected.sha256)
        return true;
    if (!canonical_text_standard02(expected.path))
        return false;

    FileReader reader;
    reader.open(source_file_path(root, expected.path));
    Sha256 hash;
    Bytes buffer(64 * 1024);
    Bytes normalized;
    normalized.reserve(buffer.size() + 1);
    uint64_t canonical_size = 0;
    bool pending_cr = false;
    for (;;)
    {
        const size_t got = reader.read(&buffer[0], buffer.size());
        if (!got)
            break;
        normalized.clear();
        for (size_t i = 0; i != got; ++i)
        {
            const unsigned char byte = buffer[i];
            if (pending_cr)
            {
                if (byte == '\n')
                {
                    normalized.push_back('\n');
                    pending_cr = false;
                    continue;
                }
                normalized.push_back('\r');
                pending_cr = false;
            }
            if (byte == '\r')
                pending_cr = true;
            else
                normalized.push_back(byte);
        }
        if (!normalized.empty())
        {
            hash.update(&normalized[0], normalized.size());
            canonical_size += normalized.size();
        }
    }
    reader.close();
    if (pending_cr)
    {
        const unsigned char cr = '\r';
        hash.update(&cr, 1);
        ++canonical_size;
    }
    return canonical_size == expected.size && hash.finish() == expected.sha256;
}

bool standard_payload_present02(const std::wstring &root, const Manifest02 &manifest)
{
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        const File02 &file = manifest.files[i];
        if (python_transient_path(file.entry.path))
            continue;
        if (!protected_standard02(file.entry.path) && exists(source_file_path(root, file.entry.path)))
            return true;
    }
    return false;
}

bool check_standard_protected02(const std::wstring &root, const Manifest02 &manifest,
    bool deep, std::string health[3])
{
    bool all_ok = true;
    bool checked[3] = { false, false, false };
    bool group_ok[3] = { true, true, true };
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        File02 file = manifest.files[i];
        if (!protected_standard02(file.entry.path))
            continue;
        const size_t group = static_cast<size_t>(file.group);
        checked[group] = true;
        const std::wstring path = source_file_path(root, file.entry.path);
        WIN32_FILE_ATTRIBUTE_DATA info;
        if (!GetFileAttributesExW(long_path(path).c_str(), GetFileExInfoStandard, &info) ||
            (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)))
        {
            group_ok[group] = false;
            all_ok = false;
            continue;
        }
        const uint64_t actual_size = (static_cast<uint64_t>(info.nFileSizeHigh) << 32) | info.nFileSizeLow;
        if (!standard_size_matches02(actual_size, file.entry.size, canonical_text_standard02(file.entry.path)))
        {
            group_ok[group] = false;
            all_ok = false;
            continue;
        }
        if (deep)
        {
            try
            {
                if (!standard_hash_matches02(root, file.entry))
                {
                    group_ok[group] = false;
                    all_ok = false;
                }
            }
            catch (const std::exception &)
            {
                group_ok[group] = false;
                all_ok = false;
            }
        }
    }
    for (size_t g = 0; g != 3; ++g)
        if (checked[g])
            health[g] = group_ok[g] ? (deep ? "verified" : "structurally-ok") : "dirty";
    return all_ok;
}

bool check_standard_tree02(const std::wstring &root, const Manifest02 &manifest, bool deep,
    bool group_required[3], std::string health[3], bool &unexpected)
{
    bool all_ok = true;
    unexpected = false;
    std::set<std::string> expected;
    for (size_t g = 0; g != 3; ++g)
    {
        if (!group_required[g])
            continue;
        const Group02 &group = manifest.groups[g];
        bool group_ok = true;
        for (uint64_t i = 0; i != group.file_count; ++i)
        {
            File02 file = manifest.files[static_cast<size_t>(group.first_file + i)];
            if (python_transient_path(file.entry.path))
                continue;
            expected.insert(file.entry.path);
            const std::wstring path = source_file_path(root, file.entry.path);
            WIN32_FILE_ATTRIBUTE_DATA info;
            if (!GetFileAttributesExW(long_path(path).c_str(), GetFileExInfoStandard, &info) ||
                (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)))
            {
                group_ok = false;
                continue;
            }
            const uint64_t actual_size = (static_cast<uint64_t>(info.nFileSizeHigh) << 32) | info.nFileSizeLow;
            if (!standard_size_matches02(actual_size, file.entry.size, canonical_text_standard02(file.entry.path)))
            {
                group_ok = false;
                continue;
            }
            if (deep && !standard_hash_matches02(root, file.entry))
                group_ok = false;
        }
        health[g] = group_ok ? (deep ? "verified" : "structurally-ok") : "dirty";
        if (!group_ok)
            all_ok = false;
    }
    const char *scan_roots[] = { "src", "runtime", "native", "docs", "scripts", "tests" };
    for (size_t i = 0; i != sizeof(scan_roots) / sizeof(scan_roots[0]); ++i)
    {
        const std::wstring scan = root + L"\\" + utf8_to_wide(scan_roots[i]);
        if (!exists(scan))
            continue;
        std::set<std::string> actual;
        scan_files_state02(scan, L"", actual);
        const std::string prefix = std::string(scan_roots[i]) + "/";
        for (std::set<std::string>::const_iterator it = actual.begin(); it != actual.end(); ++it)
        {
            const std::string path = prefix + *it;
            if (python_transient_path(path))
                continue;
            if (!expected.count(path) && !protected_standard02(path))
                unexpected = true;
        }
    }
    if (unexpected)
        all_ok = false;
    return all_ok;
}

std::string finalized_standard_generation02(const std::wstring &root)
{
    try
    {
        const Bytes data = read_bytes02(state_path02(root, "var/state/packs-finalized"), 65);
        if (data.size() == 65 && data[64] == '\n')
            return std::string(data.begin(), data.begin() + 64);
    }
    catch (const std::exception &)
    {
    }
    return "";
}

bool standard_pack_volumes_absent02(const Loaded02 &loaded)
{
    for (size_t i = 0; i != loaded.manifest.volumes.size(); ++i)
    {
        const Volume02 &volume = loaded.manifest.volumes[i];
        if (exists(volume_path02(loaded.generation_dir, PPL02_GROUP_NAMES[volume.group], volume.index)))
            return false;
    }
    return true;
}

bool check_lazy_base02(const std::wstring &root, const Manifest02 &manifest, bool deep,
    std::string health[3], bool &unexpected)
{
    bool ok = true;
    bool group_ok[3] = { true, true, true };
    bool checked[3] = { false, false, false };
    std::set<std::string> allowed;
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        File02 file = manifest.files[i];
        if (python_transient_path(file.entry.path))
            continue;
        const bool base = lazy_base_path02(file);
        const bool optional = lazy_feature_path02(file.entry.path, 1) || lazy_feature_path02(file.entry.path, 2);
        if (base || optional)
            allowed.insert(file.entry.path);
        if (!base)
            continue;
        const size_t group = static_cast<size_t>(file.group);
        checked[group] = true;
        const std::wstring path = source_file_path(root, file.entry.path);
        WIN32_FILE_ATTRIBUTE_DATA info;
        if (!GetFileAttributesExW(long_path(path).c_str(), GetFileExInfoStandard, &info) ||
            (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)))
        {
            group_ok[group] = false;
            ok = false;
            continue;
        }
        const uint64_t size = (static_cast<uint64_t>(info.nFileSizeHigh) << 32) | info.nFileSizeLow;
        if (!standard_size_matches02(size, file.entry.size, canonical_text_standard02(file.entry.path)))
        {
            group_ok[group] = false;
            ok = false;
            continue;
        }
        if (deep)
        {
            try
            {
                if (!standard_hash_matches02(root, file.entry))
                {
                    group_ok[group] = false;
                    ok = false;
                }
            }
            catch (const std::exception &)
            {
                group_ok[group] = false;
                ok = false;
            }
        }
    }
    const char *scan_roots[] = { "src", "runtime", "native", "docs", "scripts", "tests" };
    unexpected = false;
    for (size_t i = 0; i != sizeof(scan_roots) / sizeof(scan_roots[0]); ++i)
    {
        const std::wstring scan = root + L"\\" + utf8_to_wide(scan_roots[i]);
        if (!exists(scan))
            continue;
        std::set<std::string> actual;
        scan_files_state02(scan, L"", actual);
        const std::string prefix = std::string(scan_roots[i]) + "/";
        for (std::set<std::string>::const_iterator it = actual.begin(); it != actual.end(); ++it)
        {
            const std::string path = prefix + *it;
            if (!python_transient_path(path) && !allowed.count(path))
                unexpected = true;
        }
    }
    for (size_t g = 0; g != 3; ++g)
        if (checked[g])
            health[g] = group_ok[g] ? (deep ? "verified" : "structurally-ok") : "dirty";
    return ok && !unexpected;
}

bool check_lazy_feature02(const std::wstring &root, const Manifest02 &manifest, bool deep,
    uint32_t feature)
{
    bool found = false;
    for (size_t i = 0; i != manifest.files.size(); ++i)
    {
        File02 file = manifest.files[i];
        if (!lazy_feature_path02(file.entry.path, feature))
            continue;
        found = true;
        const std::wstring path = source_file_path(root, file.entry.path);
        WIN32_FILE_ATTRIBUTE_DATA info;
        if (!GetFileAttributesExW(long_path(path).c_str(), GetFileExInfoStandard, &info) ||
            (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)))
            return false;
        const uint64_t size = (static_cast<uint64_t>(info.nFileSizeHigh) << 32) | info.nFileSizeLow;
        if (!standard_size_matches02(size, file.entry.size, canonical_text_standard02(file.entry.path)))
            return false;
        if (deep)
        {
            try
            {
                if (!standard_hash_matches02(root, file.entry))
                    return false;
            }
            catch (const std::exception &)
            {
                return false;
            }
        }
    }
    return found;
}

void standard_cache_health02(const std::wstring &root, StateReport02 &report, const Loaded02 &loaded, bool deep)
{
    const std::wstring cache = state_path02(root, "var/cache/portable_runtime/" + report.generation);
    if (report.generation.empty() || !exists(cache))
        return;
    try
    {
        const Bytes complete = read_bytes02(state_path02(cache, "complete.pplcache"), 256);
        const std::string full_expected = report.generation + "\npython,disk,sources\n";
        const std::string lazy_expected = lazy_expected_marker02(cache, report.generation, loaded.manifest, -1);
        const std::string actual(complete.begin(), complete.end());
        const std::wstring payload = state_path02(cache, "payload");
        if (actual == full_expected)
        {
            report.cache_mode = "full";
            report.cache_generation = report.generation;
            bool required[3] = { true, true, true };
            bool unexpected = false;
            const bool ok = check_standard_tree02(payload, loaded.manifest, deep,
                required, report.cache_health, unexpected);
            if (!ok || unexpected)
                add_issue_state(report, "CACHE_INVALID");
            for (size_t feature = 0; feature != 3; ++feature)
            {
                const bool supported = lazy_feature_supported02(loaded.manifest, static_cast<uint32_t>(feature));
                report.backend_present[feature] = ok && supported;
                report.backend_verified[feature] = ok && deep && supported;
                report.backend_state[feature] = supported ? (ok ? (deep ? "verified" : "structurally-ok") : "invalid") : "absent";
                if (ok && supported)
                    report.backend_generation[feature] = report.generation;
            }
            return;
        }
        report.cache_mode = "lazy";
        if (actual != lazy_expected)
        {
            add_issue_state(report, actual.find("lazy-v1") != std::string::npos ? "CACHE_INVALID" : "CACHE_GENERATION_MISMATCH");
            report.cache_generation = "invalid";
            report.lazy_base_health = "invalid";
            report.backend_state[0] = "invalid";
            return;
        }
        report.cache_generation = report.generation;
        bool unexpected = false;
        const bool base_ok = check_lazy_base02(payload, loaded.manifest, deep, report.cache_health, unexpected);
        const bool cpu_supported = lazy_feature_supported02(loaded.manifest, 0);
        const bool cpu_marker = cpu_supported && lazy_marker_matches02(cache, report.generation, loaded.manifest, 0);
        const bool cpu_files = cpu_supported && check_lazy_feature02(payload, loaded.manifest, deep, 0);
        const bool cpu_ok = base_ok && (!cpu_supported || (cpu_marker && cpu_files));
        report.lazy_base_health = base_ok && cpu_ok ? (deep ? "verified" : "structurally-ok") : "invalid";
        report.backend_present[0] = cpu_supported && (cpu_marker || cpu_files);
        report.backend_verified[0] = cpu_supported && cpu_ok && deep;
        report.backend_state[0] = cpu_supported ? (cpu_ok ? (deep ? "verified" : "structurally-ok") : "invalid") : "absent";
        if (cpu_supported && cpu_ok)
            report.backend_generation[0] = report.generation;
        if (!base_ok || (cpu_supported && !cpu_ok))
        {
            add_issue_state(report, "CACHE_INVALID");
            add_issue_state(report, "BACKEND_UNVERIFIED");
        }
        for (uint32_t feature = 1; feature != 3; ++feature)
        {
            const bool marker = lazy_marker_matches02(cache, report.generation, loaded.manifest, feature);
            const bool physical = lazy_any_feature_file02(payload, loaded.manifest, feature);
            if (!marker && !physical)
                continue;
            report.backend_present[feature] = true;
            const bool ok = marker && check_lazy_feature02(payload, loaded.manifest, deep, feature);
            report.backend_verified[feature] = ok && deep;
            report.backend_state[feature] = ok ? (deep ? "verified" : "structurally-ok") : "invalid";
            if (ok)
                report.backend_generation[feature] = report.generation;
            else
                add_issue_state(report, "BACKEND_UNVERIFIED");
        }
    }
    catch (const std::exception &)
    {
        add_issue_state(report, "CACHE_INVALID");
        report.cache_generation = "invalid";
        report.cache_health[0] = "invalid";
        report.cache_health[1] = "invalid";
        report.lazy_base_health = "invalid";
    }
}

StateReport02 collect_standard02(const std::wstring &root, bool deep)
{
    StateReport02 report;
    report.layout = "standard-v1";
    const std::wstring packs = state_path02(root, "packs");
    const std::wstring journal = state_path02(root, "var/state/transition.json");
    report.state_explicit = exists(state_path02(root, "var/state/mode"));
    const std::string stored_mode = read_mode02(root);
    if (stored_mode == "hybrid")
    {
        report.legacy_selected = "hybrid";
        report.selected = "ready";
    }
    else
        report.selected = stored_mode;
    if (exists(journal))
    {
        report.operation = "interrupted";
        report.recovery = "required";
        add_issue_state(report, "TRANSITION_INTERRUPTED");
    }

    Loaded02 loaded;
    bool have_generation = false;
    if (exists(packs))
    {
        try
        {
            loaded = load_generation02(packs, false);
            have_generation = true;
            report.generation = loaded.id;
            const bool finalized = report.selected == "unpacked" &&
                finalized_standard_generation02(root) == loaded.id && standard_pack_volumes_absent02(loaded);
            if (finalized)
            {
                for (size_t g = 0; g != 3; ++g)
                    report.pack_health[g] = "absent";
            }
            else
            {
                validate_inventory02(loaded);
                structural_pack_health02(loaded, report);
                if (deep)
                {
                    verify_loaded02(loaded);
                    for (size_t g = 0; g != 3; ++g)
                        if (report.pack_health[g] != "invalid")
                            report.pack_health[g] = "verified";
                }
            }
        }
        catch (const std::exception &)
        {
            add_issue_state(report, "PACK_INVALID");
            for (size_t g = 0; g != 3; ++g)
                report.pack_health[g] = "invalid";
            have_generation = false;
        }
    }

    bool payload_present = have_generation && standard_payload_present02(root, loaded.manifest);
    bool payload_ok = false;
    bool protected_ok = true;
    if (payload_present)
    {
        bool required[3] = { true, true, true };
        bool unexpected = false;
        const bool hash_files = deep;
        payload_ok = check_standard_tree02(root, loaded.manifest, hash_files, required,
            report.payload_health, unexpected);
        if (!payload_ok)
            add_issue_state(report, report.selected == "development" ? "DEVELOPMENT_DIRTY" : "PAYLOAD_INVALID");
        if (unexpected)
            add_issue_state(report, "PAYLOAD_UNOWNED_FILE");
    }
    if (have_generation && !payload_present)
    {
        bool required[3] = { false, false, false };
        bool unexpected = false;
        std::string health[3];
        (void)check_standard_tree02(root, loaded.manifest, false, required, health, unexpected);
        if (unexpected)
            add_issue_state(report, "PAYLOAD_UNOWNED_FILE");
        if (report.selected == "ready")
        {
            protected_ok = check_standard_protected02(root, loaded.manifest, deep, report.payload_health);
            if (!protected_ok)
                add_issue_state(report, "PAYLOAD_INVALID");
        }
    }
    if (have_generation)
        standard_cache_health02(root, report, loaded, deep);

    if (report.selected.empty())
        report.selected = have_generation ? "development" : "ordinary";
    if (report.selected == "development")
        report.dirty = !payload_present ? 1 : (deep ? (payload_ok ? 0 : 1) : (payload_ok ? -1 : 1));
    const bool ordinary_ready = report.selected == "ordinary" && ordinary_launch_ready02(root);
    if (report.selected == "ordinary" && !ordinary_ready)
        add_issue_state(report, "PAYLOAD_INCOMPLETE");

    const bool cache_ok = report.selected == "ready" && have_generation &&
        report.cache_generation == report.generation &&
        std::find(report.issues.begin(), report.issues.end(), "CACHE_INVALID") == report.issues.end() &&
        std::find(report.issues.begin(), report.issues.end(), "CACHE_GENERATION_MISMATCH") == report.issues.end();
    report.prepared_cache = cache_ok;
    report.first_run = report.selected == "ready" && !cache_ok;

    if (report.cache_generation == "mismatch")
        report.observed = "mixed-generation";
    else if (report.selected == "development" && payload_ok)
        report.observed = "development";
    else if (report.selected == "ready" && have_generation && protected_ok)
        report.observed = "ready";
    else if (report.selected == "unpacked" && payload_ok)
        report.observed = "unpacked";
    else if (report.selected == "ordinary" && ordinary_ready)
        report.observed = "ordinary";
    else
        report.observed = "incomplete";

    report.can_launch = ((report.selected == "development" || report.selected == "unpacked") && payload_ok) ||
        (report.selected == "ready" && cache_ok && protected_ok) || ordinary_ready;
    std::sort(report.issues.begin(), report.issues.end());
    return report;
}

int status_standard02(const std::wstring &root, bool deep)
{
    const StateReport02 report = collect_standard02(root, deep);
    std::cout << state_json02(report, deep ? "verify-standard" : "status-standard");
    return report.issues.empty() ? 0 : 2;
}
