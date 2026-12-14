// Release smoke test: the example of bindings/cpp/README.md, built against a packed
// corfs-c archive (include/ and lib/) and run on an archive holding data/readme.txt.
#include "corfs.hpp"
#include <iostream>
#include <string>

int main(int argc, char **argv) {
    if (argc != 2) {
        return 2;
    }
    try {
        corfs::archive a = corfs::archive::open_mapped(argv[1]);
        if (auto f = a.open_file("data/readme.txt")) {
            corfs::file_istream in(std::move(*f));
            std::string line;
            while (std::getline(in, line)) {
                std::cout << line << '\n';
            }
        } else {
            return 1;
        }
        for (const corfs::entry &e : a.list("data")) {
            std::cout << (e.kind == corfs::entry_kind::dir ? "D " : "F ") << e.name << ' ' << e.size << '\n';
        }
    } catch (const corfs::error &e) {
        std::cerr << e.code() << ": " << e.what() << '\n';
        return 1;
    }
}
