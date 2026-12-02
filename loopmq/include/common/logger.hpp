#pragma once

#include <cstdio>
#include <cstring>
#include <mutex>

namespace mq {

enum class LogLevel : int { Debug = 0, Info = 1, Warn = 2, Error = 3 };

class Logger {
  public:
    static Logger& Instance() {
        static Logger inst;
        return inst;
    }

    void SetLevel(LogLevel level) { level_ = level; }

    template <typename... Args>
    void Log(LogLevel level, const char* file, int line, const char* fmt,
             Args... args) {
        if (level < level_) return;
        std::lock_guard<std::mutex> lock(mu_);
        const char* tag = LevelTag(level);
        // Extract filename from full path
        const char* fname = std::strrchr(file, '/');
        if (!fname) fname = std::strrchr(file, '\\');
        fname = fname ? fname + 1 : file;
        std::fprintf(stderr, "[%s] %s:%d  ", tag, fname, line);
        std::fprintf(stderr, fmt, args...);
        std::fprintf(stderr, "\n");
    }

  private:
    Logger() = default;
    LogLevel level_ = LogLevel::Info;
    std::mutex mu_;

    static const char* LevelTag(LogLevel l) {
        switch (l) {
            case LogLevel::Debug: return "DBG";
            case LogLevel::Info:  return "INF";
            case LogLevel::Warn:  return "WRN";
            case LogLevel::Error: return "ERR";
        }
        return "???";
    }
};

}  // namespace mq

// Convenience macros
#define MQ_LOG_DEBUG(fmt, ...) \
    mq::Logger::Instance().Log(mq::LogLevel::Debug, __FILE__, __LINE__, fmt, ##__VA_ARGS__)
#define MQ_LOG_INFO(fmt, ...) \
    mq::Logger::Instance().Log(mq::LogLevel::Info, __FILE__, __LINE__, fmt, ##__VA_ARGS__)
#define MQ_LOG_WARN(fmt, ...) \
    mq::Logger::Instance().Log(mq::LogLevel::Warn, __FILE__, __LINE__, fmt, ##__VA_ARGS__)
#define MQ_LOG_ERROR(fmt, ...) \
    mq::Logger::Instance().Log(mq::LogLevel::Error, __FILE__, __LINE__, fmt, ##__VA_ARGS__)
