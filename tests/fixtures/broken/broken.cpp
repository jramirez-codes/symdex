/// Before the error.
class Before {
public:
    int one() { return 1; }
};

PROJECT_BEGIN_NAMESPACE

/// Behind an unknown macro.
class PROJECT_EXPORT Exported : public Before {
public:
    int two() { return one() + 1; }
};

PROJECT_END_NAMESPACE

int broken() { return +; }

int after() { return 2; }

int unclosed( { return 3; }
