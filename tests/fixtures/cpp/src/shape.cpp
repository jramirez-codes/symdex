#include "geo/shape.hpp"

#include <utility>

namespace {
int count() { return 1; }
}

namespace geo {

class Canvas {
public:
    void line(double length);
};

Shape::Shape(std::string name) : name_(std::move(name)) {}
Shape::~Shape() = default;

Shape *Shape::parse(const std::string &text) {
    return new Square(text.size() + count());
}

bool Shape::operator<(const Shape &other) const { return area() < other.area(); }

Square::Square(double side) : Shape("square"), side(side) {}

double Square::area() const { return detail::math::square(side); }

void Square::draw(Canvas &canvas) const { canvas.line(scale(side)); }

double scale(double length, int by) { return length * by; }

double detail::math::square(double x) { return x * x; }

}

void geo::Canvas::line(double) {}

std::string &operator<<(std::string &out, const geo::Shape &shape) { return out; }
