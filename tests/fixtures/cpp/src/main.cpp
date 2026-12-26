#include <geo/shape.hpp>

extern "C" {
#include "legacy.h"
}

namespace g = geo;

// An unrelated `move`: `std::move` is not it.
void move(int by) {}

double qualified(const geo::Shape &shape) {
    return geo::scale(shape.area()) + g::detail::math::square(2);
}

void run() {
    using namespace geo;
    Shape *shape = Shape::parse("1");
    Square *square = new geo::Square(largest<double>(1, 2));
    Box<int> box;
    box.get();
    auto text = std::move(shape);
    legacy_init(::qualified(*square));
}

int main() {
    run();
    return 0;
}
