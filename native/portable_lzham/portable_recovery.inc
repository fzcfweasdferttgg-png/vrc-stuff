// Conservative standard-v1 recovery for interrupted native transitions.

struct RecoveryJournal02
{
    std::string target;
    std::string phase;
    std::string generation;
};

struct RecoveryResult02
{
    std::string result;
    std::string action;
    std::string state;
    std::string generation;
    bool journal_present;
    int can_launch;
    std::vector<std::string> issues;
    RecoveryResult02() : journal_present(true), can_launch(-1) {}
};

class RecoveryError02 : public std::runtime_error
{
public:
    std::string result;
    explicit RecoveryError02(const std::string &code, const std::string &result_value = "rejected")
        : std::runtime_error(code), result(result_value) {}
    virtual ~RecoveryError02() throw() {}
};

RecoveryJournal02 read_recovery_journal02(const std::wstring &root)
{
    const std::wstring path = state_path02(root, "var/state/transition.json");
    if (!exists(path))
        throw RecoveryError02("RECOVERY_JOURNAL_MISSING");
    Bytes data;
    try { data = read_bytes02(path, 4096); }
    catch (const std::exception &) { throw RecoveryError02("RECOVERY_JOURNAL_INVALID"); }
    const std::string text(data.begin(), data.end());
    const std::string prefix = "{\"schema\":\"pplstate-journal-v1\",\"target\":\"";
    const std::string middle = "\",\"phase\":\"";
    const std::string generation_marker = "\",\"generation\":";
    if (text.compare(0, prefix.size(), prefix) != 0)
        throw RecoveryError02("RECOVERY_JOURNAL_INVALID");
    const size_t target_start = prefix.size();
    const size_t target_end = text.find(middle, target_start);
    if (target_end == std::string::npos)
        throw RecoveryError02("RECOVERY_JOURNAL_INVALID");
    const size_t phase_start = target_end + middle.size();
    const size_t phase_end = text.find(generation_marker, phase_start);
    if (phase_end == std::string::npos)
        throw RecoveryError02("RECOVERY_JOURNAL_INVALID");
    RecoveryJournal02 journal;
    journal.target = text.substr(target_start, target_end - target_start);
    journal.phase = text.substr(phase_start, phase_end - phase_start);
    const size_t generation_start = phase_end + generation_marker.size();
    const std::string null_suffix = "null}\n";
    if (text.compare(generation_start, null_suffix.size(), null_suffix) == 0 &&
        generation_start + null_suffix.size() == text.size())
    {
        journal.generation = "";
    }
    else
    {
        if (generation_start >= text.size() || text[generation_start] != '"' ||
            text.size() < generation_start + 67 || text.compare(text.size() - 3, 3, "\"}\n") != 0)
            throw RecoveryError02("RECOVERY_JOURNAL_INVALID");
        journal.generation = text.substr(generation_start + 1, 64);
        if (generation_start + 1 + 64 + 3 != text.size())
            throw RecoveryError02("RECOVERY_JOURNAL_INVALID");
    }
    const bool valid_target = journal.target == "development" || journal.target == "ready" ||
        journal.target == "hybrid" || journal.target == "unpacked";
    const bool valid_phase = journal.phase == "verifying" || journal.phase == "verified" ||
        journal.phase == "publishing" || journal.phase == "finalizing";
    if (!valid_target || !valid_phase || (journal.target != "unpacked" && journal.phase == "finalizing") ||
        (journal.phase == "verifying" && !journal.generation.empty()) ||
        (journal.phase != "verifying" && journal.generation.empty()))
        throw RecoveryError02("RECOVERY_JOURNAL_INVALID");
    return journal;
}

std::string recovery_current_generation02(const std::wstring &root)
{
    try
    {
        const Bytes current = read_bytes02(state_path02(root, "packs/current"), 65);
        if (current.size() == 65 && current[64] == '\n')
            return std::string(current.begin(), current.begin() + 64);
    }
    catch (const std::exception &)
    {
    }
    return "";
}

std::string recovery_public_mode02(const std::wstring &root)
{
    try
    {
        const std::string selected = read_mode02(root);
        return selected == "hybrid" ? "ready" : selected;
    }
    catch (const std::exception &)
    {
        return "";
    }
}

void print_recovery02(const RecoveryResult02 &result)
{
    std::ostringstream out;
    out << "{\"schema\":\"pplstate-recovery-v1\",\"command\":\"recover-standard\",\"layout\":\"standard-v1\",\"result\":\""
        << result.result << "\",\"action\":\"" << result.action << "\",\"recovered_state\":";
    if (result.state.empty()) out << "null"; else out << '"' << result.state << '"';
    out << ",\"generation_id\":";
    if (result.generation.empty()) out << "null"; else out << '"' << result.generation << '"';
    out << ",\"journal_present\":" << (result.journal_present ? "true" : "false")
        << ",\"can_launch\":";
    if (result.can_launch < 0) out << "null"; else out << (result.can_launch ? "true" : "false");
    out << ",\"issue_codes\":[";
    for (size_t i = 0; i != result.issues.size(); ++i)
    {
        if (i) out << ',';
        out << '"' << json_escape_state(result.issues[i]) << '"';
    }
    out << "]}\n";
    std::cout << out.str();
}

void remove_recovery_journal02(const std::wstring &root)
{
    if (!DeleteFileW(long_path(state_path02(root, "var/state/transition.json")).c_str()))
        throw RecoveryError02("RECOVERY_JOURNAL_REMOVE_FAILED", "failed");
}

RecoveryResult02 recovery_success02(const std::string &action, const std::string &state,
    const std::string &generation, bool can_launch)
{
    RecoveryResult02 result;
    result.result = "recovered";
    result.action = action;
    result.state = state;
    result.generation = generation;
    result.journal_present = false;
    result.can_launch = can_launch ? 1 : 0;
    return result;
}

std::wstring recovery_staging02(const std::wstring &root, const std::string &label)
{
    const std::wstring transitions = state_path02(root, "var/cache/portable_runtime/transitions");
    create_directories02(transitions);
    char suffix[96];
    sprintf_s(suffix, sizeof(suffix), "recovery-%s-%lu-%lu", label.c_str(),
        static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
    const std::wstring staging = transitions + L"\\" + utf8_to_wide(suffix);
    if (!CreateDirectoryW(long_path(staging).c_str(), NULL))
        throw RecoveryError02("RECOVERY_STAGING_FAILED", "failed");
    return staging;
}

void require_recovery_cache_if_present02(const std::wstring &root, const Loaded02 &loaded)
{
    const std::wstring cache = state_path02(root, "var/cache/portable_runtime/" + loaded.id);
    if (!exists(cache))
        return;
    const std::string completion = loaded.id + "\npython,disk,sources\n";
    try
    {
        const Bytes complete = read_bytes02(state_path02(cache, "complete.pplcache"), 256);
        if (std::string(complete.begin(), complete.end()).find("lazy-v1") != std::string::npos)
        {
            if (lazy_base_condition02(cache, loaded) != LAZY_BASE_VALID02)
                throw RecoveryError02("RECOVERY_UNSAFE");
            for (uint32_t feature = 1; feature != 3; ++feature)
            {
                const bool marker = exists(lazy_feature_marker02(cache, feature));
                const bool physical = lazy_any_feature_file02(state_path02(cache, "payload"), loaded.manifest, feature);
                if (!marker && !physical)
                    continue;
                if (!lazy_marker_matches02(cache, loaded.id, loaded.manifest, feature) ||
                    !check_lazy_feature02(state_path02(cache, "payload"), loaded.manifest, true, feature))
                    throw RecoveryError02("RECOVERY_UNSAFE");
            }
            return;
        }
        if (standard_cache_condition02(cache, loaded.manifest, completion) != STANDARD_CACHE_VALID02)
            throw RecoveryError02("RECOVERY_UNSAFE");
    }
    catch (const RecoveryError02 &)
    {
        throw;
    }
    catch (const std::exception &)
    {
        throw RecoveryError02("RECOVERY_UNSAFE");
    }
}

void recovery_materialize_root02(const std::wstring &root, const Loaded02 &loaded,
    bool select_development)
{
    const std::wstring staging = recovery_staging02(root, "payload");
    bool required[3] = { true, true, true };
    materialize_groups02(loaded, staging, required);
    const std::vector<bool> skip = preflight_standard02(root, loaded.manifest, true);
    std::vector<std::string> moved;
    try
    {
        publish_standard02(root, loaded.manifest, staging, skip, moved);
        verify_standard_root_payload02(root, loaded.manifest);
        if (select_development)
            write_mode02(root, "development");
    }
    catch (...)
    {
        rollback_standard_moves02(root, staging, moved);
        throw;
    }
    remove_tree(staging);
}

size_t recovery_delete_remaining_volumes02(const Loaded02 &loaded)
{
    size_t deleted = 0;
    for (size_t i = 0; i != loaded.manifest.volumes.size(); ++i)
    {
        const Volume02 &volume = loaded.manifest.volumes[i];
        const std::wstring path = volume_path02(loaded.generation_dir, PPL02_GROUP_NAMES[volume.group], volume.index);
        if (!exists(path))
            continue;
        if (!DeleteFileW(long_path(path).c_str()))
            throw RecoveryError02("PACK_VOLUME_DELETE_FAILED", "failed");
        ++deleted;
    }
    if (!standard_pack_volumes_absent02(loaded))
        throw RecoveryError02("PACK_VOLUME_DELETE_FAILED", "failed");
    return deleted;
}

RecoveryResult02 recovery_finalize_unpacked02(const std::wstring &root, const Loaded02 &loaded)
{
    verify_standard_root_payload02(root, loaded.manifest);
    require_standard_ordinary_launch02(root);
    require_recovery_cache_if_present02(root, loaded);
    recovery_delete_remaining_volumes02(loaded);
    mark_standard_packs_finalized02(root, loaded.id);
    if (read_mode02(root) != "unpacked")
        write_mode02(root, "unpacked");
    remove_recovery_journal02(root);
    return recovery_success02("complete", "unpacked", loaded.id, true);
}

RecoveryResult02 recover_standard02_impl(const std::wstring &root, bool fixture, bool confirmed,
    bool production, PortableOperationLog02 &operation)
{
    if (fixture == production)
        throw RecoveryError02("MUTATION_GATE_REQUIRED");
    if (production)
        require_production_standard02(root);
    StateMutex02 lock(root);
    const RecoveryJournal02 journal = read_recovery_journal02(root);
    operation.set_phase("reconciling");

    Loaded02 loaded;
    try { loaded = load_generation02(state_path02(root, "packs"), false); }
    catch (const std::exception &) { throw RecoveryError02("PACK_INVALID"); }
    operation.set_generation(loaded.id);
    if (journal.phase != "verifying" && journal.generation != loaded.id)
        throw RecoveryError02("RECOVERY_GENERATION_MISMATCH");
    const std::string selected = read_mode02(root);
    const bool compatible =
        (selected == "development" && (journal.target == "ready" || journal.target == "hybrid" || journal.target == "unpacked")) ||
        (selected == "ready" && (journal.target == "ready" || journal.target == "hybrid" ||
            journal.target == "development" || journal.target == "unpacked")) ||
        (selected == "hybrid" && (journal.target == "ready" || journal.target == "hybrid")) ||
        (selected == "unpacked" && journal.target == "unpacked" && journal.phase == "finalizing");
    if (!compatible)
        throw RecoveryError02("RECOVERY_UNSAFE");

    bool pack_ok = true;
    try
    {
        validate_inventory02(loaded);
        verify_loaded02(loaded);
    }
    catch (const std::exception &)
    {
        pack_ok = false;
    }

    bool required[3] = { true, true, true };
    bool unexpected = false;
    std::string health[3];
    bool root_complete = false;
    try { root_complete = check_standard_tree02(root, loaded.manifest, true, required, health, unexpected); }
    catch (const std::exception &) { throw RecoveryError02("PAYLOAD_INVALID", "failed"); }
    const bool payload_present = standard_payload_present02(root, loaded.manifest);
    const bool protected_ok = check_standard_protected02(root, loaded.manifest, true, health);
    const bool source_compact_complete = !payload_present && protected_ok && !unexpected;
    const bool prepublication = journal.phase == "verifying" || journal.phase == "verified";

    if (prepublication)
    {
        if (!pack_ok)
            throw RecoveryError02("RECOVERY_UNSAFE");
        if (selected == "development" && !root_complete)
            throw RecoveryError02("RECOVERY_UNSAFE");
        if ((selected == "ready" || selected == "hybrid") && !source_compact_complete)
            throw RecoveryError02("RECOVERY_UNSAFE");
        if (selected == "unpacked" && !root_complete)
            throw RecoveryError02("RECOVERY_UNSAFE");
        require_recovery_cache_if_present02(root, loaded);
        remove_recovery_journal02(root);
        const std::wstring cache = state_path02(root, "var/cache/portable_runtime/" + loaded.id);
        const bool cached = selected == "ready" && exists(cache);
        const bool launchable = selected == "development" || selected == "unpacked" || cached;
        return recovery_success02("rollback", recovery_public_mode02(root), loaded.id, launchable);
    }

    if (journal.target == "development")
    {
        if (!pack_ok)
            throw RecoveryError02("RECOVERY_UNSAFE");
        require_recovery_cache_if_present02(root, loaded);
        if (!root_complete)
        {
            if (unexpected)
                throw RecoveryError02("RECOVERY_UNSAFE");
            recovery_materialize_root02(root, loaded, true);
        }
        else if (selected != "development")
            write_mode02(root, "development");
        remove_recovery_journal02(root);
        return recovery_success02("complete", "development", loaded.id, true);
    }

    if (selected == "development")
    {
        if (journal.target == "unpacked" && !pack_ok)
        {
            if (!root_complete || unexpected)
                throw RecoveryError02("RECOVERY_UNSAFE");
            if (!confirmed)
                throw RecoveryError02("CONFIRMATION_REQUIRED");
            return recovery_finalize_unpacked02(root, loaded);
        }
        if (!pack_ok)
            throw RecoveryError02("RECOVERY_UNSAFE");
        require_recovery_cache_if_present02(root, loaded);
        if (!root_complete)
        {
            if (unexpected)
                throw RecoveryError02("RECOVERY_UNSAFE");
            recovery_materialize_root02(root, loaded, false);
        }
        remove_recovery_journal02(root);
        return recovery_success02("rollback", "development", loaded.id, true);
    }

    if (selected == "ready" && journal.target == "unpacked" && source_compact_complete && pack_ok)
    {
        require_recovery_cache_if_present02(root, loaded);
        remove_recovery_journal02(root);
        const std::wstring cache = state_path02(root, "var/cache/portable_runtime/" + loaded.id);
        return recovery_success02("rollback", "ready", loaded.id, exists(cache));
    }

    if ((selected == "ready" || selected == "hybrid") &&
        (journal.target == "ready" || journal.target == "hybrid"))
    {
        if (!pack_ok || !source_compact_complete)
            throw RecoveryError02("RECOVERY_UNSAFE");
        const std::wstring cache = state_path02(root, "var/cache/portable_runtime/" + loaded.id);
        const std::string completion = loaded.id + "\npython,disk,sources\n";
        StandardCacheCondition02 condition = STANDARD_CACHE_MISSING02;
        const Bytes complete = read_bytes02(state_path02(cache, "complete.pplcache"), 256);
        const bool lazy = std::string(complete.begin(), complete.end()).find("lazy-v1") != std::string::npos;
        try
        {
            if (lazy)
                condition = lazy_base_condition02(cache, loaded) == LAZY_BASE_VALID02 ? STANDARD_CACHE_VALID02 : STANDARD_CACHE_INCOMPLETE02;
            else
                condition = standard_cache_condition02(cache, loaded.manifest, completion);
        }
        catch (const std::exception &) { throw RecoveryError02("RECOVERY_UNSAFE"); }
        if (condition != STANDARD_CACHE_VALID02)
            throw RecoveryError02("RECOVERY_UNSAFE");
        if (journal.target == "hybrid" && selected == "ready")
            write_mode02(root, "hybrid");
        remove_recovery_journal02(root);
        return recovery_success02("complete", "ready", loaded.id, true);
    }

    if (selected == "unpacked" && root_complete &&
        finalized_standard_generation02(root) == loaded.id && standard_pack_volumes_absent02(loaded))
    {
        require_recovery_cache_if_present02(root, loaded);
        remove_recovery_journal02(root);
        return recovery_success02("complete", "unpacked", loaded.id, true);
    }

    if (journal.target == "unpacked")
    {
        if (unexpected || (!root_complete && !pack_ok))
            throw RecoveryError02("RECOVERY_UNSAFE");
        try { (void)preflight_standard02(root, loaded.manifest, true); }
        catch (const std::exception &) { throw RecoveryError02("RECOVERY_UNSAFE"); }
        if (!confirmed)
            throw RecoveryError02("CONFIRMATION_REQUIRED");
        if (!root_complete)
            recovery_materialize_root02(root, loaded, false);
        return recovery_finalize_unpacked02(root, loaded);
    }

    throw RecoveryError02("RECOVERY_UNSAFE");
}

std::string recovery_exception_code02(const std::exception &error)
{
    const std::string text = error.what();
    const char *known[] = {
        "PRODUCTION_TOOL_REQUIRED", "PRODUCTION_LAYOUT_INVALID", "FIXTURE_LOCKED",
        "PAYLOAD_INVALID", "PAYLOAD_UNOWNED_FILE", "PAYLOAD_ALREADY_EXISTS", "PAYLOAD_INCOMPLETE",
        "CACHE_INVALID", "CACHE_GENERATION_MISMATCH", "PACK_VOLUME_DELETE_FAILED"
    };
    for (size_t i = 0; i != sizeof(known) / sizeof(known[0]); ++i)
        if (text.find(known[i]) != std::string::npos)
            return known[i];
    return "RECOVERY_OPERATION_FAILED";
}

int recover_standard02(const std::wstring &root, bool fixture, bool confirmed, bool production = false)
{
    std::vector<std::string> arguments;
    arguments.push_back("recover-standard");
    arguments.push_back("<root>");
    if (fixture) arguments.push_back("--fixture");
    if (production) arguments.push_back("--production");
    if (confirmed) arguments.push_back("--yes");
    arguments.push_back("--json");
    PortableOperationLog02 operation(root, "recover-standard", "recovery", arguments, fixture);
    try
    {
        const RecoveryResult02 result = recover_standard02_impl(root, fixture, confirmed, production, operation);
        operation.set_phase("complete");
        operation.success("recovery=PASS; action=" + result.action + "; recovered_state=" + result.state);
        print_recovery02(result);
        return 0;
    }
    catch (const RecoveryError02 &error)
    {
        RecoveryResult02 result;
        result.result = error.result;
        result.action = "none";
        result.generation = recovery_current_generation02(root);
        result.journal_present = exists(state_path02(root, "var/state/transition.json"));
        result.issues.push_back(error.what());
        operation.failure(error.what());
        print_recovery02(result);
        return 2;
    }
    catch (const std::exception &error)
    {
        const std::string code = recovery_exception_code02(error);
        RecoveryResult02 result;
        result.result = "failed";
        result.action = "none";
        result.generation = recovery_current_generation02(root);
        result.journal_present = exists(state_path02(root, "var/state/transition.json"));
        result.issues.push_back(code);
        operation.failure(code);
        print_recovery02(result);
        return 2;
    }
}
