// Fixed-feature ASR backend materialization for lazy standard-v1 caches.

int backend_feature_index02(const std::string &feature)
{
    for (size_t i = 0; i != 3; ++i)
        if (feature == PPL02_LAZY_FEATURES[i])
            return static_cast<int>(i);
    return -1;
}

void print_backend_result02(const std::string &result, const std::string &action,
    const std::string &feature, const std::string &generation, const std::vector<std::string> &issues,
    bool verified)
{
    std::ostringstream out;
    out << "{\"schema\":\"pplstate-backend-v1\",\"command\":\"ensure-backend-standard\",\"feature\":\""
        << feature << "\",\"result\":\"" << result << "\",\"action\":\"" << action
        << "\",\"generation_id\":";
    if (generation.empty()) out << "null"; else out << '"' << generation << '"';
    out << ",\"verified\":" << (verified ? "true" : "false") << ",\"issue_codes\":[";
    for (size_t i = 0; i != issues.size(); ++i)
    {
        if (i) out << ',';
        out << '"' << json_escape_state(issues[i]) << '"';
    }
    out << "]}\n";
    std::cout << out.str();
}

std::string backend_error_code02(const std::exception &error)
{
    const std::string text = error.what();
    const char *known[] = {
        "MUTATION_GATE_REQUIRED", "PRODUCTION_TOOL_REQUIRED", "PRODUCTION_LAYOUT_INVALID",
        "FIXTURE_LOCKED", "TRANSITION_INTERRUPTED", "BACKEND_BASE_MISSING", "BACKEND_UNSUPPORTED",
        "BACKEND_INVALID", "BACKEND_UNVERIFIED", "BACKEND_GENERATION_MISMATCH", "CACHE_INVALID",
        "CACHE_GENERATION_MISMATCH", "BACKEND_PUBLISH_FAILED", "BACKEND_STAGING_FAILED"
    };
    for (size_t i = 0; i != sizeof(known) / sizeof(known[0]); ++i)
        if (text.find(known[i]) != std::string::npos)
            return known[i];
    if (text.find("PPLPAK02") != std::string::npos || text.find("Cannot open input file") != std::string::npos)
        return "PACK_INVALID";
    return "BACKEND_MATERIALIZATION_FAILED";
}

int ensure_backend02(const std::wstring &root, const std::string &feature, bool fixture,
    bool production = false)
{
    std::vector<std::string> arguments;
    arguments.push_back("ensure-backend-standard");
    arguments.push_back("<root>");
    arguments.push_back(feature);
    if (fixture) arguments.push_back("--fixture");
    if (production) arguments.push_back("--production");
    arguments.push_back("--json");
    PortableOperationLog02 operation(root, "ensure-backend-standard", feature, arguments, fixture);
    std::string generation;
    try
    {
        if (fixture == production)
            throw std::runtime_error("MUTATION_GATE_REQUIRED");
        const int feature_index = backend_feature_index02(feature);
        if (feature_index < 0)
            throw std::runtime_error("BACKEND_UNSUPPORTED");
        if (production)
            require_production_standard02(root);
        StateMutex02 lock(root);
        if (exists(state_path02(root, "var/state/transition.json")))
            throw std::runtime_error("TRANSITION_INTERRUPTED");
        const std::string selected = read_mode02(root);
        if (selected != "ready" && selected != "hybrid")
            throw std::runtime_error("BACKEND_BASE_MISSING");
        const Loaded02 loaded = load_generation02(state_path02(root, "packs"), false);
        generation = loaded.id;
        operation.set_generation(generation);
        validate_inventory02(loaded);
        if (!lazy_feature_supported02(loaded.manifest, static_cast<uint32_t>(feature_index)))
            throw std::runtime_error("BACKEND_UNSUPPORTED");
        const StateReport02 current = collect_standard02(root, true);
        if (!current.prepared_cache || current.cache_generation != generation)
            throw std::runtime_error("BACKEND_BASE_MISSING");
        if (current.cache_mode != "lazy" && current.cache_mode != "full")
            throw std::runtime_error("BACKEND_BASE_MISSING");
        if (current.cache_mode == "full")
        {
            operation.success("backend=PASS; action=verified; feature=" + feature);
            print_backend_result02("prepared", "verified", feature, generation, std::vector<std::string>(), true);
            return 0;
        }
        const std::wstring cache = state_path02(root, "var/cache/portable_runtime/" + generation);
        const std::wstring payload = state_path02(cache, "payload");
        if (lazy_marker_matches02(cache, generation, loaded.manifest, feature_index) &&
            check_lazy_feature02(payload, loaded.manifest, true, static_cast<uint32_t>(feature_index)))
        {
            operation.success("backend=PASS; action=verified; feature=" + feature);
            print_backend_result02("prepared", "verified", feature, generation, std::vector<std::string>(), true);
            return 0;
        }
        if (exists(lazy_feature_marker02(cache, feature_index)))
            throw std::runtime_error("BACKEND_INVALID");
        const std::set<std::string> selected_paths = lazy_paths02(loaded.manifest, feature_index);
        if (selected_paths.empty())
            throw std::runtime_error("BACKEND_UNSUPPORTED");
        const std::wstring transitions = state_path02(root, "var/cache/portable_runtime/transitions");
        create_directories02(transitions);
        char suffix[96];
        sprintf_s(suffix, sizeof(suffix), "backend-%d-%lu-%lu", feature_index,
            static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
        const std::wstring staging = transitions + L"\\" + utf8_to_wide(suffix);
        if (!CreateDirectoryW(long_path(staging).c_str(), NULL))
            throw std::runtime_error("BACKEND_STAGING_FAILED");
        try
        {
            materialize_selected02(loaded, staging, selected_paths);
            std::vector<std::string> moved;
            try
            {
                for (size_t i = 0; i != loaded.manifest.files.size(); ++i)
                {
                    const File02 &file = loaded.manifest.files[i];
                    if (!selected_paths.count(file.entry.path))
                        continue;
                    const std::wstring destination = source_file_path(payload, file.entry.path);
                    if (exists(destination))
                    {
                        Entry actual;
                        actual.path = file.entry.path;
                        hash_source_file(payload, actual);
                        if (actual.size != file.entry.size || actual.sha256 != file.entry.sha256)
                            throw std::runtime_error("BACKEND_INVALID");
                        continue;
                    }
                    prepare_output_file(payload, file.entry.path);
                    const std::wstring source = source_file_path(staging, file.entry.path);
                    if (!MoveFileW(long_path(source).c_str(), long_path(destination).c_str()))
                        throw std::runtime_error("BACKEND_PUBLISH_FAILED");
                    moved.push_back(file.entry.path);
                }
            }
            catch (...)
            {
                rollback_standard_moves02(payload, staging, moved);
                throw;
            }
            write_lazy_marker02(cache, generation, loaded.manifest, feature_index);
            if (!check_lazy_feature02(payload, loaded.manifest, true, static_cast<uint32_t>(feature_index)))
                throw std::runtime_error("BACKEND_UNVERIFIED");
            remove_tree(staging);
        }
        catch (...)
        {
            if (exists(staging))
                remove_tree(staging);
            throw;
        }
        operation.success("backend=PASS; action=materialized; feature=" + feature);
        print_backend_result02("prepared", "materialized", feature, generation, std::vector<std::string>(), true);
        return 0;
    }
    catch (const std::exception &error)
    {
        const std::string code = backend_error_code02(error);
        std::vector<std::string> issues;
        issues.push_back(code);
        operation.failure(code);
        const bool rejected = code == "MUTATION_GATE_REQUIRED" || code == "PRODUCTION_TOOL_REQUIRED" ||
            code == "PRODUCTION_LAYOUT_INVALID" || code == "FIXTURE_LOCKED" || code == "TRANSITION_INTERRUPTED" ||
            code == "BACKEND_BASE_MISSING" || code == "BACKEND_UNSUPPORTED" || code == "BACKEND_INVALID" ||
            code == "BACKEND_UNVERIFIED" || code == "BACKEND_GENERATION_MISMATCH" || code == "CACHE_INVALID" ||
            code == "CACHE_GENERATION_MISMATCH" || code == "PACK_INVALID";
        print_backend_result02(rejected ? "rejected" : "failed", "none", feature, generation, issues, false);
        return 2;
    }
}
