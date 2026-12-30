// Test support for src/shield.rs: a real C++ exception, as plug-in code throws one that it does
// not catch itself. Only the shield's tests call it.
#include <stdexcept>

extern "C" void hyperion_shield_test_throw()
{
    throw 42;
}

// A standard exception with a message, to check the description the shield reads out of it.
extern "C" void hyperion_shield_test_throw_std()
{
    throw std::runtime_error("shield test");
}
