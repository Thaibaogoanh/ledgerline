#pragma once

/// The test framework: TEST(name) { ... }, ASSERT_EQ, ASSERT_TRUE. main() is
/// in test_main.cpp and runs the tests of every source file of mq_tests.

#include <cstdio>
#include <cstdlib>
#include <vector>

#include "common/logger.hpp"

// Tests register themselves in a list; main() runs them in order.
// (They used to RUN inside the static constructors. That breaks as soon as a
// test starts a thread: with MinGW the new thread blocks in the CRT startup
// lock until static initialization is over, i.e. forever.)
struct TestCase {
    const char* name;
    void (*fn)();
};
inline std::vector<TestCase>& Registry() {
    static std::vector<TestCase> r;
    return r;
}

#define TEST(name)                                            \
    static void test_##name();                                \
    static struct Register_##name {                           \
        Register_##name() {                                   \
            Registry().push_back({#name, &test_##name});      \
        }                                                     \
    } register_##name;                                        \
    static void test_##name()

#define ASSERT_EQ(a, b)                                    \
    do {                                                   \
        if ((a) != (b)) {                                  \
            std::fprintf(stderr,                           \
                "  ASSERT_EQ failed: %s:%d\n"              \
                "    LHS: %s\n    RHS: %s\n",              \
                __FILE__, __LINE__, #a, #b);               \
            std::abort();                                  \
        }                                                  \
    } while (0)

#define ASSERT_TRUE(cond)                                  \
    do {                                                   \
        if (!(cond)) {                                     \
            std::fprintf(stderr,                           \
                "  ASSERT_TRUE failed: %s:%d\n"            \
                "    condition: %s\n",                      \
                __FILE__, __LINE__, #cond);                \
            std::abort();                                  \
        }                                                  \
    } while (0)
