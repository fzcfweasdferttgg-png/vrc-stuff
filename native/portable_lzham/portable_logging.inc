// Bounded, nonfatal UTF-8 JSONL diagnostics for mutating portable operations.

std::string portable_log_json02(const std::string &text)
{
    std::ostringstream out;
    out << '"';
    const char *hex = "0123456789abcdef";
    for (size_t i = 0; i != text.size(); ++i)
    {
        const unsigned char c = static_cast<unsigned char>(text[i]);
        switch (c)
        {
        case '"': out << "\\\""; break;
        case '\\': out << "\\\\"; break;
        case '\b': out << "\\b"; break;
        case '\f': out << "\\f"; break;
        case '\n': out << "\\n"; break;
        case '\r': out << "\\r"; break;
        case '\t': out << "\\t"; break;
        default:
            if (c < 0x20)
                out << "\\u00" << hex[(c >> 4) & 15] << hex[c & 15];
            else
                out << static_cast<char>(c);
        }
    }
    out << '"';
    return out.str();
}

std::string portable_log_nullable02(const std::string &text)
{
    return text.empty() ? "null" : portable_log_json02(text);
}

std::string portable_log_timestamp02()
{
    SYSTEMTIME now;
    GetSystemTime(&now);
    char buffer[40];
    sprintf_s(buffer, sizeof(buffer), "%04u-%02u-%02uT%02u:%02u:%02u.%03uZ",
        static_cast<unsigned int>(now.wYear), static_cast<unsigned int>(now.wMonth),
        static_cast<unsigned int>(now.wDay), static_cast<unsigned int>(now.wHour),
        static_cast<unsigned int>(now.wMinute), static_cast<unsigned int>(now.wSecond),
        static_cast<unsigned int>(now.wMilliseconds));
    return buffer;
}

std::string portable_log_truncate02(std::string text, size_t maximum)
{
    if (text.size() <= maximum)
        return text;
    size_t cut = maximum;
    while (cut != 0 && (static_cast<unsigned char>(text[cut]) & 0xc0) == 0x80)
        --cut;
    return text.substr(0, cut) + "...";
}

void portable_log_replace02(std::string &text, const std::string &needle, const std::string &replacement)
{
    if (needle.empty())
        return;
    size_t offset = 0;
    while ((offset = text.find(needle, offset)) != std::string::npos)
    {
        text.replace(offset, needle.size(), replacement);
        offset += replacement.size();
    }
}

std::string portable_log_operation_id02()
{
    const char *provided = std::getenv("PURIPULY_OPERATION_ID");
    if (provided)
    {
        const std::string candidate = portable_log_truncate02(provided, 129);
        if (!candidate.empty() && candidate.size() <= 128)
        {
            bool valid = true;
            for (size_t i = 0; i != candidate.size(); ++i)
            {
                const unsigned char c = static_cast<unsigned char>(candidate[i]);
                if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                      (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '.'))
                {
                    valid = false;
                    break;
                }
            }
            if (valid)
                return candidate;
        }
    }
    char generated[96];
    sprintf_s(generated, sizeof(generated), "native-%lu-%lu",
        static_cast<unsigned long>(GetCurrentProcessId()), static_cast<unsigned long>(GetTickCount()));
    return generated;
}

class PortableOperationLog02
{
public:
    PortableOperationLog02(const std::wstring &root, const std::string &command,
        const std::string &target, const std::vector<std::string> &arguments, bool fixture)
        : root_(root), log_path_(root + L"\\var\\data_user\\logs\\portable.log"),
          command_(command), target_(target), arguments_(arguments), phase_("start"),
          operation_id_(portable_log_operation_id02()), max_bytes_(512 * 1024), finished_(false)
    {
        read_identity();
        if (fixture)
        {
            const char *test_limit = std::getenv("PPLPAK02_TEST_LOG_MAX_BYTES");
            if (test_limit)
            {
                const unsigned long requested = std::strtoul(test_limit, NULL, 10);
                if (requested >= 512 && requested <= 65536)
                    max_bytes_ = static_cast<size_t>(requested);
            }
        }
        write_event(start_json());
    }

    void set_generation(const std::string &generation) { generation_ = generation; }
    void set_phase(const std::string &phase) { phase_ = phase; }

    void success(const std::string &stdout_summary)
    {
        if (finished_)
            return;
        finished_ = true;
        write_event(result_json("success", 0, stdout_summary, "", "", ""));
    }

    void failure(const std::string &error)
    {
        if (finished_)
            return;
        finished_ = true;
        std::string sanitized = error;
        portable_log_replace02(sanitized, wide_to_utf8(root_), "<root>");
        const std::string code = error_code(sanitized);
        const std::string path = error_path(sanitized, code);
        write_event(result_json("failure", 2, "", "ERROR: " + sanitized, code, path));
    }

private:
    std::wstring root_;
    std::wstring log_path_;
    std::string command_;
    std::string target_;
    std::vector<std::string> arguments_;
    std::string selected_;
    std::string generation_;
    std::string phase_;
    std::string operation_id_;
    size_t max_bytes_;
    bool finished_;

    void read_identity()
    {
        try
        {
            const Bytes mode = read_bytes02(root_ + L"\\var\\state\\mode", 64);
            selected_.assign(mode.begin(), mode.end());
            if (selected_ != "development" && selected_ != "ready" &&
                selected_ != "hybrid" && selected_ != "unpacked")
                selected_.clear();
        }
        catch (const std::exception &)
        {
            selected_.clear();
        }
        try
        {
            const Bytes current = read_bytes02(root_ + L"\\packs\\current", 65);
            if (current.size() == 65 && current[64] == '\n')
            {
                const std::string candidate(current.begin(), current.begin() + 64);
                bool valid = true;
                for (size_t i = 0; i != candidate.size(); ++i)
                    if (!((candidate[i] >= '0' && candidate[i] <= '9') ||
                          (candidate[i] >= 'a' && candidate[i] <= 'f')))
                        valid = false;
                if (valid)
                    generation_ = candidate;
            }
        }
        catch (const std::exception &)
        {
            generation_.clear();
        }
    }

    std::string arguments_json() const
    {
        std::ostringstream out;
        out << '[';
        for (size_t i = 0; i != arguments_.size(); ++i)
        {
            if (i) out << ',';
            out << portable_log_json02(arguments_[i]);
        }
        out << ']';
        return out.str();
    }

    std::string common_json(const std::string &event) const
    {
        std::ostringstream out;
        out << "\"schema\":\"pplstate-log-v1\""
            << ",\"timestamp\":" << portable_log_json02(portable_log_timestamp02())
            << ",\"event\":" << portable_log_json02(event)
            << ",\"operation_id\":" << portable_log_json02(operation_id_)
            << ",\"process_id\":" << static_cast<unsigned long>(GetCurrentProcessId())
            << ",\"command\":" << portable_log_json02(command_)
            << ",\"arguments\":" << arguments_json()
            << ",\"selected_mode\":" << portable_log_nullable02(selected_)
            << ",\"target\":" << portable_log_nullable02(target_)
            << ",\"generation_id\":" << portable_log_nullable02(generation_)
            << ",\"phase\":" << portable_log_json02(phase_);
        return out.str();
    }

    std::string start_json() const
    {
        return "{" + common_json("operation_start") + "}\n";
    }

    std::string result_json(const std::string &result, int exit_code,
        const std::string &stdout_summary, const std::string &stderr_summary,
        const std::string &error_code_value, const std::string &error_path_value) const
    {
        std::ostringstream out;
        out << '{' << common_json("operation_result")
            << ",\"result\":" << portable_log_json02(result)
            << ",\"exit_code\":" << exit_code
            << ",\"stdout_summary\":" << portable_log_nullable02(portable_log_truncate02(stdout_summary, 2048))
            << ",\"stderr_summary\":" << portable_log_nullable02(portable_log_truncate02(stderr_summary, 2048));
        if (result == "failure")
            out << ",\"error_code\":" << portable_log_json02(error_code_value)
                << ",\"error_path\":" << portable_log_nullable02(error_path_value);
        out << "}\n";
        return out.str();
    }

    static std::string error_code(const std::string &error)
    {
        const size_t end = error.find_first_of(" :[\r\n");
        const std::string candidate = error.substr(0, end);
        if (candidate.empty())
            return "NATIVE_ERROR";
        for (size_t i = 0; i != candidate.size(); ++i)
            if (!((candidate[i] >= 'A' && candidate[i] <= 'Z') ||
                  (candidate[i] >= '0' && candidate[i] <= '9') || candidate[i] == '_'))
                return "NATIVE_ERROR";
        return candidate;
    }

    static std::string error_path(const std::string &error, const std::string &code)
    {
        if (code == "TRANSITION_INTERRUPTED" || code == "TRANSITION_JOURNAL_REMOVE_FAILED")
            return "var/state/transition.json";
        if (code == "PRODUCTION_TOOL_REQUIRED")
            return "tools/portable_runtime.exe";
        if (code == "PACK_INVALID")
            return "packs";
        if (code == "PACK_VOLUME_DELETE_FAILED")
        {
            const size_t separator = error.find(": ");
            if (separator != std::string::npos)
            {
                std::string path = portable_log_truncate02(error.substr(separator + 2), 1024);
                std::replace(path.begin(), path.end(), '\\', '/');
                return path;
            }
            return "packs";
        }
        return "";
    }

    std::wstring mutex_name() const
    {
        std::wstring canonical = canonical_directory_state02(root_) + L"\\var\\data_user\\logs\\portable.log";
        CharUpperBuffW(&canonical[0], static_cast<DWORD>(canonical.size()));
        Sha256 sha;
        const std::string key = wide_to_utf8(canonical);
        sha.update(key.data(), key.size());
        return utf8_to_wide("Local\\PPLPAK02-Log-" + hex_digest(sha.finish()));
    }

    void rotate_if_needed(size_t incoming) const
    {
        WIN32_FILE_ATTRIBUTE_DATA info;
        if (!GetFileAttributesExW(long_path(log_path_).c_str(), GetFileExInfoStandard, &info) ||
            (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)))
            return;
        const uint64_t size = (static_cast<uint64_t>(info.nFileSizeHigh) << 32) | info.nFileSizeLow;
        if (!size || size + incoming <= max_bytes_)
            return;
        const std::wstring first = log_path_ + L".1";
        const std::wstring second = log_path_ + L".2";
        DeleteFileW(long_path(second).c_str());
        if (exists(first))
            MoveFileExW(long_path(first).c_str(), long_path(second).c_str(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH);
        MoveFileExW(long_path(log_path_).c_str(), long_path(first).c_str(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH);
    }

    void write_event(const std::string &line) const
    {
        HANDLE mutex = NULL;
        HANDLE file = INVALID_HANDLE_VALUE;
        bool owned = false;
        try
        {
            mutex = CreateMutexW(NULL, FALSE, mutex_name().c_str());
            if (!mutex)
                throw std::runtime_error("logging mutex unavailable");
            const DWORD wait = WaitForSingleObject(mutex, 2000);
            if (wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED)
                throw std::runtime_error("logging mutex busy");
            owned = true;
            create_directories02(log_path_.substr(0, log_path_.find_last_of(L'\\')));
            rotate_if_needed(line.size());
            file = CreateFileW(long_path(log_path_).c_str(), FILE_APPEND_DATA,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL, NULL);
            if (file == INVALID_HANDLE_VALUE)
                throw std::runtime_error("logging append unavailable");
            DWORD written = 0;
            if (!WriteFile(file, line.data(), static_cast<DWORD>(line.size()), &written, NULL) ||
                written != line.size())
                throw std::runtime_error("logging append incomplete");
            FlushFileBuffers(file);
        }
        catch (const std::exception &)
        {
        }
        if (file != INVALID_HANDLE_VALUE)
            CloseHandle(file);
        if (mutex)
        {
            if (owned)
                ReleaseMutex(mutex);
            CloseHandle(mutex);
        }
    }
};
