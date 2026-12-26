#pragma once

#include <string>

namespace geo {

class Canvas;

/// Anything with an area.
class Shape {
public:
    explicit Shape(std::string name);
    virtual ~Shape();
    /** The area, in square units. */
    virtual double area() const = 0;
    const std::string &name() const { return name_; }
    static Shape *parse(const std::string &text);
    bool operator<(const Shape &other) const;

private:
    std::string name_;
};

struct Square : public Shape {
    Square(double side);
    double area() const override;
    void draw(Canvas &canvas) const;
    double side;
};

//! Scales a length.
double scale(double length, int by = 2);
double scale(float length);

namespace detail::math {
constexpr double kUnit = 1.0;
double square(double x);
}

/*! Holds one value. */
template <typename T>
class Box {
public:
    T get() const;
    void set(T value);

private:
    T value_;
};

// The larger one.
template <typename T>
T largest(T a, T b) {
    return a < b ? b : a;
}

using Pair = Box<Square>;

template <typename T>
concept Sized = requires(T t) { t.area(); };

}

#include "shape.inl"
