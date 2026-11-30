// Experimental native status/verify and fixture-only state transitions.
// Included after PPLPAK02 operations; no launcher or actual target-state integration.

const char *PPLSTATE_MODES[4] = { "development", "ready", "hybrid", "unpacked" };

struct StateReport02
{
    std::string selected;
    std::string observed;
    std::string layout;
    std::string generation;
    std::string cache_generation;
    std::string cache_mode;
    std::string lazy_base_health;
    std::string backend_state[3];
    std::string backend_generation[3];
    bool backend_present[3];
    bool backend_verified[3];
    std::string legacy_selected;
    std::string operation;
    std::string recovery;
    bool can_launch;
    bool state_explicit;
    bool first_run;
    bool prepared_cache;
    int dirty; // -1 = null
    std::string pack_health[3];
    std::string payload_health[3];
    std::string cache_health[3];
    std::vector<std::string> issues;
    StateReport02() : layout("fixture-v1"), cache_mode("none"), lazy_base_health("not-required"),
        operation("idle"), recovery("none"), can_launch(false),
        state_explicit(false), first_run(false), prepared_cache(false), dirty(-1)
    {
        for (size_t i = 0; i != 3; ++i)
        {
            pack_health[i] = "absent";
            payload_health[i] = "absent";
            cache_health[i] = "not-required";
            backend_state[i] = "absent";
            backend_present[i] = false;
            backend_verified[i] = false;
        }
    }
};

std::string json_escape_state(const std::string &text)
{
    std::string out;
    for (size_t i = 0; i != text.size(); ++i)
    {
        const unsigned char c = text[i];
        if (c == '"' || c == '\\') { out += '\\'; out += static_cast<char>(c); }
        else if (c == '\n') out += "\\n";
        else if (c == '\r') out += "\\r";
        else if (c == '\t') out += "\\t";
        else if (c < 32) { out += '?'; }
        else out += static_cast<char>(c);
    }
    return out;
}

void json_field_state(std::ostringstream &out, const char *name, const std::string &value, bool quote = true)
{
    out << '"' << name << "\":";
    if (quote) out << '"' << json_escape_state(value) << '"';
    else out << value;
}

void add_issue_state(StateReport02 &report, const std::string &code)
{
    if (std::find(report.issues.begin(), report.issues.end(), code) == report.issues.end())
        report.issues.push_back(code);
}

std::wstring state_path02(const std::wstring &root, const std::string &relative)
{
    return root + L"\\" + slashes_to_windows(utf8_to_wide(relative));
}

std::string read_mode02(const std::wstring &root)
{
    const std::wstring path = state_path02(root, "var/state/mode");
    if (!exists(path))
        return "";
    const Bytes data = read_bytes02(path, 64);
    const std::string mode(data.begin(), data.end());
    for (size_t i = 0; i != 4; ++i)
        if (mode == PPLSTATE_MODES[i])
            return mode;
    throw std::runtime_error("Invalid selected portable mode");
}

void replace_file_state02(const std::wstring &path, const Bytes &data)
{
    create_directories02(path.substr(0, path.find_last_of(L'\\')));
    char suffix[64];
    sprintf_s(suffix, sizeof(suffix), ".tmp-%lu-%lu", static_cast<unsigned long>(GetCurrentProcessId()),
        static_cast<unsigned long>(GetTickCount()));
    const std::wstring temporary = path + utf8_to_wide(suffix);
    try
    {
        write_bytes02(temporary, data, true);
        bool replaced = false;
        for (int attempt = 0; attempt != 3; ++attempt)
        {
            if (MoveFileExW(long_path(temporary).c_str(), long_path(path).c_str(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH))
            {
                replaced = true;
                break;
            }
            const DWORD error = GetLastError();
            const bool transient = error == ERROR_ACCESS_DENIED ||
                error == ERROR_SHARING_VIOLATION || error == ERROR_LOCK_VIOLATION;
            if (!transient || attempt == 2)
                break;
            Sleep(50);
        }
        if (!replaced)
            throw std::runtime_error("Cannot atomically replace fixture state file");
    }
    catch (...)
    {
        DeleteFileW(long_path(temporary).c_str());
        throw;
    }
}

void write_mode02(const std::wstring &root, const std::string &mode)
{
    const Bytes data(mode.begin(), mode.end());
    replace_file_state02(state_path02(root, "var/state/mode"), data);
}

void write_journal02(const std::wstring &root, const std::string &target, const std::string &phase,
    const std::string &generation)
{
    std::ostringstream json;
    json << "{\"schema\":\"pplstate-journal-v1\",\"target\":\"" << target
         << "\",\"phase\":\"" << phase << "\",\"generation\":";
    if (generation.empty()) json << "null"; else json << '"' << generation << '"';
    json << "}\n";
    const std::string text = json.str();
    replace_file_state02(state_path02(root, "var/state/transition.json"), Bytes(text.begin(), text.end()));
}

void scan_files_state02(const std::wstring &root, const std::wstring &relative, std::set<std::string> &files)
{
    const std::wstring directory = relative.empty() ? root : root + L"\\" + relative;
    WIN32_FIND_DATAW data;
    HANDLE find = FindFirstFileW(long_path(directory + L"\\*").c_str(), &data);
    if (find == INVALID_HANDLE_VALUE)
        throw std::runtime_error("Cannot enumerate fixture payload");
    do
    {
        if (!std::wcscmp(data.cFileName, L".") || !std::wcscmp(data.cFileName, L".."))
            continue;
        if (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT)
        {
            FindClose(find);
            throw std::runtime_error("Fixture payload reparse point is not allowed");
        }
        const std::wstring child = relative.empty() ? data.cFileName : relative + L"\\" + data.cFileName;
        if (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)
            scan_files_state02(root, child, files);
        else
        {
            std::wstring posix = child;
            std::replace(posix.begin(), posix.end(), L'\\', L'/');
            files.insert(wide_to_utf8(posix));
        }
    } while (FindNextFileW(find, &data));
    FindClose(find);
}

bool check_tree_state02(const std::wstring &root, const Manifest02 &manifest, bool deep,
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
            expected.insert(file.entry.path);
            const std::wstring path = source_file_path(root, file.entry.path);
            const DWORD attributes = GetFileAttributesW(long_path(path).c_str());
            if (attributes == INVALID_FILE_ATTRIBUTES || (attributes & FILE_ATTRIBUTE_DIRECTORY) ||
                (attributes & FILE_ATTRIBUTE_REPARSE_POINT))
            {
                group_ok = false;
                continue;
            }
            WIN32_FILE_ATTRIBUTE_DATA info;
            if (!GetFileAttributesExW(long_path(path).c_str(), GetFileExInfoStandard, &info))
            {
                group_ok = false;
                continue;
            }
            const uint64_t actual_size = (static_cast<uint64_t>(info.nFileSizeHigh) << 32) | info.nFileSizeLow;
            if (actual_size != file.entry.size)
            {
                group_ok = false;
                continue;
            }
            if (deep)
            {
                const Bytes expected_hash = file.entry.sha256;
                hash_source_file(root, file.entry);
                if (file.entry.sha256 != expected_hash)
                    group_ok = false;
            }
        }
        health[g] = group_ok ? (deep ? "verified" : "structurally-ok") : "dirty";
        if (!group_ok)
            all_ok = false;
    }
    if (exists(root))
    {
        std::set<std::string> actual;
        scan_files_state02(root, L"", actual);
        for (std::set<std::string>::const_iterator it = actual.begin(); it != actual.end(); ++it)
            if (!expected.count(*it))
                unexpected = true;
    }
    if (unexpected)
        all_ok = false;
    return all_ok;
}

void structural_pack_health02(const Loaded02 &loaded, StateReport02 &report)
{
    for (size_t g = 0; g != 3; ++g)
    {
        const Group02 &group = loaded.manifest.groups[g];
        bool ok = true;
        for (uint64_t j = 0; j != group.volume_count; ++j)
        {
            const Volume02 &volume = loaded.manifest.volumes[static_cast<size_t>(group.first_volume + j)];
            const std::wstring path = volume_path02(loaded.generation_dir, group.name, volume.index);
            WIN32_FILE_ATTRIBUTE_DATA info;
            if (!GetFileAttributesExW(long_path(path).c_str(), GetFileExInfoStandard, &info))
            {
                ok = false;
                continue;
            }
            const uint64_t size = (static_cast<uint64_t>(info.nFileSizeHigh) << 32) | info.nFileSizeLow;
            if (size != volume.file_size)
                ok = false;
        }
        report.pack_health[g] = ok ? "structurally-ok" : "invalid";
        if (!ok)
        {
            add_issue_state(report, "PACK_VOLUME_INVALID");
            add_issue_state(report, "PACK_INVALID");
        }
    }
}

bool ordinary_launch_ready02(const std::wstring &payload)
{
    const char *required[] = {
        "runtime/python/python.exe",
        "runtime/python/python314.dll",
        "runtime/python/python314.zip",
        "runtime/python/python314._pth",
        "src/puripuly_heart/__init__.py"
    };
    for (size_t i = 0; i != sizeof(required) / sizeof(required[0]); ++i)
    {
        const std::wstring path = source_file_path(payload, required[i]);
        WIN32_FILE_ATTRIBUTE_DATA info;
        if (!GetFileAttributesExW(long_path(path).c_str(), GetFileExInfoStandard, &info) ||
            (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) ||
            (info.nFileSizeHigh == 0 && info.nFileSizeLow == 0))
            return false;
    }
    return true;
}

StateReport02 collect_state02(const std::wstring &root, bool deep)
{
    StateReport02 report;
    const std::wstring packs = state_path02(root, "packs");
    const std::wstring payload = state_path02(root, "payload");
    const std::wstring journal = state_path02(root, "var/state/transition.json");
    report.selected = read_mode02(root);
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
            loaded = load_generation02(packs);
            have_generation = true;
            report.generation = loaded.id;
            structural_pack_health02(loaded, report);
            if (deep)
            {
                verify_loaded02(loaded);
                for (size_t g = 0; g != 3; ++g)
                    if (report.pack_health[g] != "invalid")
                        report.pack_health[g] = "verified";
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

    bool payload_ok = false;
    if (exists(payload))
    {
        if (have_generation)
        {
            bool required[3] = { true, true, true };
            bool unexpected = false;
            const bool hash_files = deep || report.selected == "development";
            payload_ok = check_tree_state02(payload, loaded.manifest, hash_files, required,
                report.payload_health, unexpected);
            if (!payload_ok)
                add_issue_state(report, report.selected == "development" ? "DEVELOPMENT_DIRTY" : "PAYLOAD_INVALID");
            if (unexpected)
                add_issue_state(report, "PAYLOAD_UNOWNED_FILE");
        }
        else
        {
            for (size_t g = 0; g != 3; ++g)
                report.payload_health[g] = "present-unverified";
        }
    }

    bool cache_ok = false;
    const std::wstring cache = state_path02(root, "var/cache/portable_runtime/" + report.generation);
    if (!report.generation.empty() && exists(cache))
    {
        try
        {
            const Bytes complete = read_bytes02(state_path02(cache, "complete.pplcache"), 128);
            const std::string expected = report.generation + "\npython,disk\n";
            const std::string actual(complete.begin(), complete.end());
            if (actual != expected)
            {
                add_issue_state(report, "CACHE_GENERATION_MISMATCH");
                report.cache_generation = "mismatch";
            }
            else
            {
                report.cache_generation = report.generation;
                bool required[3] = { true, true, false };
                bool unexpected = false;
                cache_ok = check_tree_state02(state_path02(cache, "payload"), loaded.manifest, deep,
                    required, report.cache_health, unexpected);
                if (!cache_ok || unexpected)
                    add_issue_state(report, "CACHE_INVALID");
            }
        }
        catch (const std::exception &)
        {
            add_issue_state(report, "CACHE_INVALID");
            report.cache_generation = "invalid";
            report.cache_health[0] = "invalid";
            report.cache_health[1] = "invalid";
            cache_ok = false;
        }
    }

    if (report.selected.empty())
        report.selected = have_generation ? "development" : "ordinary";
    if (report.selected == "development")
        report.dirty = exists(payload) ? (payload_ok ? 0 : 1) : 1;
    const bool ordinary_ready = report.selected == "ordinary" && exists(payload) && ordinary_launch_ready02(payload);
    if (report.selected == "ordinary" && exists(payload) && !ordinary_ready)
        add_issue_state(report, "PAYLOAD_INCOMPLETE");

    if (report.cache_generation == "mismatch")
        report.observed = "mixed-generation";
    else if (report.selected == "development" && payload_ok)
        report.observed = "development";
    else if (report.selected == "ready" && have_generation)
        report.observed = "ready";
    else if (report.selected == "hybrid" && have_generation && cache_ok)
        report.observed = "hybrid";
    else if (report.selected == "unpacked" && payload_ok)
        report.observed = "unpacked";
    else if (report.selected == "ordinary" && ordinary_ready)
        report.observed = "ordinary";
    else
        report.observed = "incomplete";

    report.can_launch = ((report.selected == "development" || report.selected == "unpacked") && payload_ok) ||
        (report.selected == "hybrid" && have_generation && cache_ok) ||
        (report.selected == "ordinary" && ordinary_ready);
    std::sort(report.issues.begin(), report.issues.end());
    return report;
}

std::string state_json02(const StateReport02 &report, const std::string &command)
{
    std::ostringstream out;
    out << "{\"schema\":\"pplstate-status-v1\",";
    json_field_state(out, "command", command); out << ',';
    json_field_state(out, "layout", report.layout); out << ',';
    json_field_state(out, "selected_mode", report.selected); out << ',';
    json_field_state(out, "observed_state", report.observed); out << ',';
    out << "\"generation_id\":";
    if (report.generation.empty()) out << "null"; else out << '"' << report.generation << '"';
    out << ",\"manifest_identity\":";
    if (report.generation.empty()) out << "null"; else out << '"' << report.generation << '"';
    out << ",\"can_launch\":" << (report.can_launch ? "true" : "false");
    out << ",\"dirty\":";
    if (report.dirty < 0) out << "null"; else out << (report.dirty ? "true" : "false");
    if (report.layout == "standard-v1")
    {
        out << ",\"state_explicit\":" << (report.state_explicit ? "true" : "false")
            << ",\"first_run\":" << (report.first_run ? "true" : "false")
            << ",\"prepared_cache\":" << (report.prepared_cache ? "true" : "false")
            << ",\"legacy_selected_mode\":";
        if (report.legacy_selected.empty()) out << "null";
        else out << '"' << report.legacy_selected << '"';
        out << ",\"cache_mode\":\"" << report.cache_mode << "\""
            << ",\"lazy_cache_health\":{\"base\":\"" << report.lazy_base_health << "\"}"
            << ",\"backends\":{";
        const char *features[3] = { "asr-cpu", "asr-vulkan", "asr-cuda" };
        for (size_t i = 0; i != 3; ++i)
        {
            if (i) out << ',';
            out << '"' << features[i] << "\":{\"state\":\"" << report.backend_state[i]
                << "\",\"present\":" << (report.backend_present[i] ? "true" : "false")
                << ",\"verified\":" << (report.backend_verified[i] ? "true" : "false")
                << ",\"generation\":";
            if (report.backend_generation[i].empty()) out << "null";
            else out << '"' << report.backend_generation[i] << '"';
            out << '}';
        }
        out << '}';
        out << ",\"available_actions\":[";
        if (report.operation == "idle")
        {
            if (report.selected == "development")
                out << "\"ready\",\"unpacked\"";
            else if (report.selected == "ready" && report.legacy_selected.empty())
                out << "\"ready\",\"development\",\"unpacked\"";
            else if (report.selected == "ready")
                out << "\"ready\"";
        }
        out << ']';
    }
    out << ",\"pack_health\":{";
    for (size_t g = 0; g != 3; ++g)
    {
        if (g) out << ',';
        json_field_state(out, PPL02_GROUP_NAMES[g], report.pack_health[g]);
    }
    out << "},\"payload_health\":{";
    for (size_t g = 0; g != 3; ++g)
    {
        if (g) out << ',';
        json_field_state(out, PPL02_GROUP_NAMES[g], report.payload_health[g]);
    }
    out << "},\"cache_health\":{";
    for (size_t g = 0; g != 3; ++g)
    {
        if (g) out << ',';
        json_field_state(out, PPL02_GROUP_NAMES[g], report.cache_health[g]);
    }
    out << "},\"cache_generation\":";
    if (report.cache_generation.empty()) out << "null"; else out << '"' << report.cache_generation << '"';
    out << ",\"operation\":{\"state\":\"" << report.operation << "\",\"journal_present\":"
        << (report.operation == "idle" ? "false" : "true") << "}";
    out << ",\"recovery\":{\"required\":" << (report.recovery == "required" ? "true" : "false")
        << ",\"action\":\"" << report.recovery << "\"}";
    out << ",\"issue_codes\":[";
    for (size_t i = 0; i != report.issues.size(); ++i)
    {
        if (i) out << ',';
        out << '"' << report.issues[i] << '"';
    }
    out << "]}\n";
    return out.str();
}

int status02(const std::wstring &root, bool deep)
{
    StateReport02 report = collect_state02(root, deep);
    std::cout << state_json02(report, deep ? "verify" : "status");
    return report.issues.empty() ? 0 : 2;
}

std::wstring canonical_directory_state02(const std::wstring &root)
{
    HANDLE directory = CreateFileW(long_path(root).c_str(), FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS, NULL);
    if (directory == INVALID_HANDLE_VALUE)
        throw std::runtime_error("Cannot open fixture root for canonical locking");
    DWORD length = GetFinalPathNameByHandleW(directory, NULL, 0, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    if (!length)
    {
        CloseHandle(directory);
        throw std::runtime_error("Cannot canonicalize fixture root");
    }
    std::vector<wchar_t> buffer(static_cast<size_t>(length) + 1, L'\0');
    length = GetFinalPathNameByHandleW(directory, &buffer[0], static_cast<DWORD>(buffer.size()),
        FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    CloseHandle(directory);
    if (!length || length >= buffer.size())
        throw std::runtime_error("Cannot read canonical fixture root");
    std::wstring canonical(&buffer[0], length);
    if (canonical.compare(0, 8, L"\\\\?\\UNC\\") == 0)
        canonical = L"\\\\" + canonical.substr(8);
    else if (canonical.compare(0, 4, L"\\\\?\\") == 0)
        canonical = canonical.substr(4);
    if (!canonical.empty())
        CharUpperBuffW(&canonical[0], static_cast<DWORD>(canonical.size()));
    return canonical;
}

std::wstring canonical_file_state02(const std::wstring &path)
{
    HANDLE file = CreateFileW(long_path(path).c_str(), FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, 0, NULL);
    if (file == INVALID_HANDLE_VALUE)
        throw std::runtime_error("Cannot open production tool for canonical validation");
    DWORD length = GetFinalPathNameByHandleW(file, NULL, 0, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    if (!length)
    {
        CloseHandle(file);
        throw std::runtime_error("Cannot canonicalize production tool");
    }
    std::vector<wchar_t> buffer(static_cast<size_t>(length) + 1, L'\0');
    length = GetFinalPathNameByHandleW(file, &buffer[0], static_cast<DWORD>(buffer.size()),
        FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    CloseHandle(file);
    if (!length || length >= buffer.size())
        throw std::runtime_error("Cannot read canonical production tool");
    std::wstring canonical(&buffer[0], length);
    if (canonical.compare(0, 8, L"\\\\?\\UNC\\") == 0)
        canonical = L"\\\\" + canonical.substr(8);
    else if (canonical.compare(0, 4, L"\\\\?\\") == 0)
        canonical = canonical.substr(4);
    if (!canonical.empty())
        CharUpperBuffW(&canonical[0], static_cast<DWORD>(canonical.size()));
    return canonical;
}

class StateMutex02
{
    HANDLE handle_;
public:
    StateMutex02(const std::wstring &root) : handle_(NULL)
    {
        Sha256 sha;
        const std::string key = wide_to_utf8(canonical_directory_state02(root));
        sha.update(key.data(), key.size());
        const std::string name = "Local\\PPLPAK02-State-" + hex_digest(sha.finish());
        handle_ = CreateMutexW(NULL, FALSE, utf8_to_wide(name).c_str());
        if (!handle_ || WaitForSingleObject(handle_, 0) != WAIT_OBJECT_0)
        {
            if (handle_) CloseHandle(handle_);
            handle_ = NULL;
            throw std::runtime_error("FIXTURE_LOCKED");
        }
    }
    ~StateMutex02()
    {
        if (handle_) { ReleaseMutex(handle_); CloseHandle(handle_); }
    }
private:
    StateMutex02(const StateMutex02 &);
    StateMutex02 &operator=(const StateMutex02 &);
};

void materialize_groups02(const Loaded02 &loaded, const std::wstring &staging, bool required[3])
{
    for (size_t g = 0; g != 3; ++g)
    {
        if (!required[g])
            continue;
        const Group02 &group = loaded.manifest.groups[g];
        std::vector<Entry> entries;
        for (uint64_t i = 0; i != group.file_count; ++i)
            entries.push_back(loaded.manifest.files[static_cast<size_t>(group.first_file + i)].entry);
        ExtractionSink sink(entries, staging);
        sink.prepare();
        for (uint64_t j = 0; j != group.volume_count; ++j)
        {
            const Bytes raw = decode_volume02(loaded, loaded.manifest.volumes[static_cast<size_t>(group.first_volume + j)]);
            sink.write(&raw[0], raw.size());
        }
        sink.prepare();
        if (!sink.complete())
            throw std::runtime_error("Fixture group materialization incomplete");
    }
}

int transition02(const std::wstring &root, const std::string &target, bool fixture, bool confirmed)
{
    if (!fixture)
        throw std::runtime_error("Fixture transitions require --fixture");
    StateMutex02 lock(root);
    if (exists(state_path02(root, "var/state/transition.json")))
        throw std::runtime_error("TRANSITION_INTERRUPTED");
    const std::string selected = read_mode02(root);
    if (selected == "development" && target == "ready" && !confirmed)
        throw std::runtime_error("Development to Ready requires --yes");
    if (!((selected == "development" && target == "ready") ||
          (selected == "ready" && target == "hybrid") ||
          (selected == "hybrid" && target == "unpacked")))
        throw std::runtime_error("UNSUPPORTED_TRANSITION");

    write_journal02(root, target, "verifying", "");
    try
    {
        const Loaded02 loaded = load_generation02(state_path02(root, "packs"));
        verify_loaded02(loaded);
        write_journal02(root, target, "verified", loaded.id);
        const std::wstring payload = state_path02(root, "payload");
        const std::wstring transitions = state_path02(root, "var/cache/portable_runtime/transitions");
        create_directories02(transitions);
        char suffix[80];
        sprintf_s(suffix, sizeof(suffix), "%s-%lu-%lu", target.c_str(),
            static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
        const std::wstring staging = transitions + L"\\" + utf8_to_wide(suffix);
        if (!CreateDirectoryW(long_path(staging).c_str(), NULL))
            throw std::runtime_error("Cannot create fixture transition staging");

        if (target == "ready")
        {
            StateReport02 current = collect_state02(root, true);
            if (!current.can_launch || current.dirty != 0)
                throw std::runtime_error("DEVELOPMENT_DIRTY");
            const std::wstring retired = staging + L"\\old-payload";
            if (!MoveFileW(long_path(payload).c_str(), long_path(retired).c_str()))
                throw std::runtime_error("Cannot stage Development payload");
            try
            {
                write_mode02(root, "ready");
            }
            catch (...)
            {
                MoveFileW(long_path(retired).c_str(), long_path(payload).c_str());
                throw;
            }
            remove_tree(retired);
            remove_tree(staging);
        }
        else if (target == "hybrid")
        {
            bool required[3] = { true, true, false };
            create_directories02(staging + L"\\payload");
            materialize_groups02(loaded, staging + L"\\payload", required);
            const std::string completion = loaded.id + "\npython,disk\n";
            write_bytes02(staging + L"\\complete.pplcache", Bytes(completion.begin(), completion.end()), true);
            const std::wstring final_cache = state_path02(root, "var/cache/portable_runtime/" + loaded.id);
            if (exists(final_cache))
            {
                Bytes complete;
                try
                {
                    complete = read_bytes02(final_cache + L"\\complete.pplcache", 128);
                }
                catch (const std::exception &)
                {
                    throw std::runtime_error("CACHE_INVALID");
                }
                const std::string actual(complete.begin(), complete.end());
                if (actual != completion)
                    throw std::runtime_error("CACHE_GENERATION_MISMATCH");
                bool unexpected = false;
                std::string health[3] = { "", "", "not-required" };
                if (!check_tree_state02(final_cache + L"\\payload", loaded.manifest, true, required, health, unexpected) || unexpected)
                    throw std::runtime_error("CACHE_INVALID");
                remove_tree(staging);
            }
            else if (!MoveFileW(long_path(staging).c_str(), long_path(final_cache).c_str()))
                throw std::runtime_error("Cannot publish Hybrid cache");
            write_mode02(root, "hybrid");
        }
        else
        {
            if (exists(payload))
                throw std::runtime_error("PAYLOAD_ALREADY_EXISTS");
            bool required[3] = { true, true, true };
            materialize_groups02(loaded, staging, required);
            if (!MoveFileW(long_path(staging).c_str(), long_path(payload).c_str()))
                throw std::runtime_error("Cannot publish Unpacked payload");
            write_mode02(root, "unpacked");
        }
        if (!DeleteFileW(long_path(state_path02(root, "var/state/transition.json")).c_str()))
            throw std::runtime_error("TRANSITION_JOURNAL_REMOVE_FAILED");
    }
    catch (...)
    {
        // Journal and staging are deliberately retained for conservative recovery.
        throw;
    }
    std::cout << "transition=PASS\ntarget=" << target << "\n";
    return 0;
}
