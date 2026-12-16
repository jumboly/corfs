// Exercises corfs.hpp against the archives that bindings/c/tests/cpp.rs builds in the
// current directory. Compiled as C++17 and C++20 and run by that test; prints "ok"
// at the end if every check passed. Arguments: the URLs of test.corfs and large.corfs
// served over HTTP, for the remote checks (or "remote 0" without URL support).
//
// Kept ASCII-only (the Japanese names are written as UTF-8 escapes) so that no
// compiler needs to be told the source encoding.
#include "corfs.hpp"

#include <atomic>
#include <cstdio>
#include <cstring>
#include <iterator>
#include <string>
#include <thread>
#include <type_traits>
#include <vector>

static int failures = 0;

#define CHECK(cond)                                                                \
    do {                                                                           \
        if (!(cond)) {                                                             \
            std::printf("FAILED line %d: %s\n", __LINE__, #cond);                  \
            failures++;                                                            \
        }                                                                          \
    } while (0)

// Runs `body` and expects a corfs::error with code `want`.
#define CHECK_THROWS(want, body)                                                   \
    do {                                                                           \
        bool thrown_ = false;                                                      \
        try {                                                                      \
            body;                                                                  \
        } catch (const corfs::error &e_) {                                         \
            thrown_ = true;                                                        \
            if (e_.code() != (want)) {                                             \
                std::printf("FAILED line %d: code %d, expected %d: %s\n",          \
                            __LINE__, (int)e_.code(), (int)(want), e_.what());     \
                failures++;                                                        \
            }                                                                      \
        }                                                                          \
        if (!thrown_) {                                                            \
            std::printf("FAILED line %d: no exception from %s\n", __LINE__, #body); \
            failures++;                                                            \
        }                                                                          \
    } while (0)

// Japanese "nihongo", "fairu.txt" and "konnichiwa" in UTF-8.
#define JA "\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e"
#define JA_FILE "\xe3\x83\x95\xe3\x82\xa1\xe3\x82\xa4\xe3\x83\xab.txt"
#define KONNICHIWA "\xe3\x81\x93\xe3\x82\x93\xe3\x81\xab\xe3\x81\xa1\xe3\x81\xaf"

// The tree of bindings/c/tests/common plus lines.txt ("one\ntwo\nthree\n").
static const std::size_t BIG = 2500; // files in big/

// What the static types promise: handles move but do not copy.
static_assert(!std::is_copy_constructible<corfs::archive>::value, "");
static_assert(std::is_nothrow_move_constructible<corfs::archive>::value, "");
static_assert(!std::is_copy_constructible<corfs::file>::value, "");
static_assert(std::is_nothrow_move_constructible<corfs::file>::value, "");
static_assert(!std::is_copy_constructible<corfs::listing>::value, "");
static_assert(std::is_move_constructible<corfs::listing>::value, "");
static_assert(!std::is_move_constructible<corfs::file_istream>::value, "");
static_assert(std::is_same<std::iterator_traits<corfs::listing::iterator>::iterator_category,
                           std::input_iterator_tag>::value,
              "");

static std::string c_txt() {
    std::string s;
    for (unsigned i = 0; i < 1000; i++) {
        s.push_back(static_cast<char>(i % 251));
    }
    return s;
}

static std::string large_bin() {
    std::string s;
    for (unsigned i = 0; i < 200000; i++) {
        s.push_back(static_cast<char>((i * 7) % 253));
    }
    return s;
}

static std::vector<std::string> names(corfs::listing l, std::string *kinds_seen = nullptr) {
    std::vector<std::string> out;
    std::string k;
    for (const corfs::entry &e : l) {
        out.push_back(e.name);
        k.push_back(e.kind == corfs::entry_kind::file ? 'F' : 'D');
    }
    if (kinds_seen != nullptr) {
        *kinds_seen = k;
    }
    return out;
}

static std::string big_name(std::size_t i) {
    char b[16];
    std::snprintf(b, sizeof b, "f%04u.txt", static_cast<unsigned>(i));
    return b;
}

static void info_and_stat(const corfs::archive &a) {
    corfs::archive_info i = a.info();
    CHECK(i.file_count == BIG + 6);
    CHECK(i.archive_size > 64);
    CHECK(!i.case_insensitive);

    auto s = a.stat("a.txt");
    CHECK(s && s->kind == corfs::entry_kind::file && s->size == 5);
    s = a.stat("dir");
    CHECK(s && s->kind == corfs::entry_kind::dir && s->size == 0);
    s = a.stat("");
    CHECK(s && s->kind == corfs::entry_kind::dir);
    CHECK(!a.stat("nope"));
    CHECK(!a.stat("a//b"));
    CHECK(!a.stat("/a.txt"));
    s = a.stat(JA "/" JA_FILE);
    CHECK(s && s->size == std::strlen(KONNICHIWA));
    // A string_view that is not NUL-terminated: only its length counts.
    std::string_view longer("a.txt.more");
    CHECK(a.stat(longer.substr(0, 5)));
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)a.stat("\xff"));

    CHECK(!a.open_file("nope"));
    CHECK(!a.open_file("dir")); // a directory is not a file
}

static void files(const corfs::archive &a) {
    auto f = a.open_file("a.txt");
    CHECK(f.has_value());
    if (!f) {
        return;
    }
    CHECK(f->size() == 5);
    CHECK(f->read_all() == "hello");
    char buf[16];
    CHECK(f->read_at(1, buf, 3) == 3 && std::memcmp(buf, "ell", 3) == 0);
    CHECK(f->read_at(3, buf, sizeof buf) == 2);
    CHECK(f->read_at(99, buf, sizeof buf) == 0);

    corfs::bytes_view v = f->data();
    CHECK(v.size == 5 && std::memcmp(v.data, "hello", 5) == 0);
#ifdef __cpp_lib_span
    std::span<const std::byte> sp = f->span();
    CHECK(sp.size() == 5 && sp[0] == std::byte{'h'});
    std::printf("span 1\n");
#else
    std::printf("span 0\n");
#endif
    // Moving the file keeps the mapping: the view stays valid in the new owner.
    corfs::file g = std::move(*f);
    CHECK(std::memcmp(v.data, "hello", 5) == 0);
    CHECK(g.read_all() == "hello");

    auto e = a.open_file("empty.bin");
    CHECK(e && e->size() == 0 && e->read_all().empty());
    CHECK(e && e->data().size == 0);

    auto c = a.open_file("dir/sub/c.txt");
    CHECK(c && c->read_all() == c_txt());

    auto ja = a.open_file(JA "/" JA_FILE);
    CHECK(ja && ja->read_all() == KONNICHIWA);
}

static void streams(const corfs::archive &a) {
    auto f = a.open_file("lines.txt");
    CHECK(f.has_value());
    if (!f) {
        return;
    }
    corfs::file_istream in(std::move(*f));
    std::string line;
    std::vector<std::string> lines;
    while (std::getline(in, line)) {
        lines.push_back(line);
    }
    CHECK(lines.size() == 3 && lines[0] == "one" && lines[1] == "two" && lines[2] == "three");
    CHECK(in.eof());

    in.clear();
    in.seekg(4);
    CHECK(in.tellg() == 4);
    char buf[8] = {};
    in.read(buf, 3);
    CHECK(in.gcount() == 3 && std::memcmp(buf, "two", 3) == 0);
    CHECK(in.tellg() == 7);
    in.seekg(-5, std::ios::end); // "one\ntwo\nthree\n": the "hree\n" at 9
    CHECK(in.tellg() == 9);
    CHECK(std::getline(in, line) && line == "hree");
    in.seekg(-3, std::ios::cur);
    CHECK(in.get() == 'e');
    CHECK(in.unget() && in.get() == 'e'); // putback only moves the position
    in.seekg(0, std::ios::end);
    CHECK(in.tellg() == 14);
    CHECK(in.get() == std::char_traits<char>::eof() && in.eof());

    // Out of range: the seek fails and leaves failbit.
    in.clear();
    in.seekg(15);
    CHECK(in.fail());
    in.clear();
    in.seekg(-1);
    CHECK(in.fail());
    in.clear();
    in.seekg(0);
    // Reading past the end gives what there is.
    char big[100];
    in.read(big, sizeof big);
    CHECK(in.gcount() == 14 && std::memcmp(big, "one\ntwo\nthree\n", 14) == 0);
    CHECK(in.eof());

    // istreambuf_iterator over a mapped file.
    auto c = a.open_file("dir/sub/c.txt");
    corfs::file_istream cin_(std::move(*c));
    std::string all((std::istreambuf_iterator<char>(cin_)), std::istreambuf_iterator<char>());
    CHECK(all == c_txt());

    auto e = a.open_file("empty.bin");
    corfs::file_istream ein(std::move(*e));
    CHECK(ein.get() == std::char_traits<char>::eof() && ein.eof());
    ein.clear();
    CHECK(ein.tellg() == 0);
    ein.seekg(0, std::ios::end);
    CHECK(!ein.fail() && ein.tellg() == 0);
}

static void listings(const corfs::archive &a) {
    std::string kinds;
    auto root = names(a.list(), &kinds);
    std::vector<std::string> want = {"a.txt", "empty.bin", "lines.txt", "big",
                                     "dir",   "emptydir",  JA};
    CHECK(root == want);
    CHECK(kinds == "FFFDDDD");
    CHECK(names(a.list("", corfs::list_kinds::files)) ==
          (std::vector<std::string>{"a.txt", "empty.bin", "lines.txt"}));
    CHECK(names(a.list("", corfs::list_kinds::dirs)) ==
          (std::vector<std::string>{"big", "dir", "emptydir", JA}));
    CHECK(names(a.list("emptydir")).empty());

    // Sizes come with the entries.
    for (const auto &e : a.list("dir")) {
        CHECK((e.name == "b.txt" && e.size == 3) || (e.name == "sub" && e.size == 0));
    }

    // More entries than one batch of the C iterator (1024).
    auto big = names(a.list("big"));
    CHECK(big.size() == BIG);
    bool in_order = big.size() == BIG;
    for (std::size_t i = 0; in_order && i < BIG; i++) {
        in_order = big[i] == big_name(i);
    }
    CHECK(in_order);

    // Resuming after an entry, across a batch boundary.
    auto rest = names(a.list("big", corfs::list_kinds::all, corfs::entry_kind::file, "f1023.txt"));
    CHECK(rest.size() == BIG - 1024 && rest.front() == "f1024.txt" &&
          rest.back() == big_name(BIG - 1));
    rest = names(a.list("", corfs::list_kinds::all, corfs::entry_kind::file, "lines.txt"));
    CHECK(rest == (std::vector<std::string>{"big", "dir", "emptydir", JA}));
    rest = names(a.list("", corfs::list_kinds::all, corfs::entry_kind::dir, "dir"));
    CHECK(rest == (std::vector<std::string>{"emptydir", JA}));
    // The name to resume after must not be empty; checked when iteration starts.
    CHECK_THROWS(CORFS_INVALID_ARGUMENT,
                 (void)names(a.list("", corfs::list_kinds::all, corfs::entry_kind::file, "")));

    // Entries own their names: collecting them through the iterators is safe.
    corfs::listing l = a.list("dir");
    std::vector<corfs::entry> v(l.begin(), l.end());
    CHECK(v.size() == 2 && v[0].name == "b.txt" && v[1].name == "sub");
    // Post-increment hands back the entry it moved past.
    corfs::listing l2 = a.list("dir");
    auto it = l2.begin();
    corfs::entry first = it++;
    CHECK(first.name == "b.txt" && it->name == "sub");
    CHECK(++it == l2.end());

    CHECK_THROWS(CORFS_NOT_FOUND, (void)a.list("a.txt"));
    CHECK_THROWS(CORFS_NOT_FOUND, (void)a.list("nope"));
    try {
        (void)a.list("nope");
    } catch (const corfs::error &e) {
        CHECK(std::strstr(e.what(), "nope") != nullptr);
    }
}

static void moved_from(corfs::archive a) {
    corfs::archive b = std::move(a);
    // The moved-from object has no handle: every use throws, nothing crashes.
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)a.info());
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)a.stat("a.txt"));
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)a.open_file("a.txt"));
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)a.list());

    auto f = b.open_file("a.txt");
    corfs::file g = std::move(*f);
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)f->size());
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)f->read_all());
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)f->data());
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, corfs::file_istream s(std::move(*f)));

    corfs::listing l = b.list("dir");
    corfs::listing m = std::move(l);
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)l.begin());
    CHECK(names(std::move(m)).size() == 2);

    // Files and listings outlive the archive object.
    corfs::listing later = b.list("dir");
    { corfs::archive gone = std::move(b); }
    CHECK(g.read_all() == "hello");
    CHECK(names(std::move(later)).size() == 2);
}

static void errors() {
    CHECK_THROWS(CORFS_NOT_FOUND, (void)corfs::archive::open_mapped("missing.corfs"));
    try {
        (void)corfs::archive::open_mapped("missing.corfs");
    } catch (const corfs::error &e) {
        CHECK(std::strstr(e.what(), "missing.corfs") != nullptr);
    }
    CHECK_THROWS(CORFS_CORRUPT, (void)corfs::archive::open_mapped("corrupt.corfs"));
    CHECK_THROWS(CORFS_INVALID_ARGUMENT, (void)corfs::archive::open_mapped("\xff.corfs"));
}

/* The same archive read without a mapping: same answers, no zero-copy access. */
static void unmapped() {
    corfs::archive a = corfs::archive::open_unmapped("test.corfs");
    CHECK(a.info().file_count == BIG + 6);
    CHECK(a.stat("a.txt")->size == 5);
    CHECK(!a.stat("nope"));
    CHECK(names(a.list("big")).size() == BIG);
    auto c = a.open_file("dir/sub/c.txt");
    CHECK(c && c->read_all() == c_txt());
    CHECK_THROWS(CORFS_UNSUPPORTED, (void)c->data());
    CHECK_THROWS(CORFS_NOT_FOUND, (void)corfs::archive::open_unmapped("missing.corfs"));
    CHECK_THROWS(CORFS_CORRUPT, (void)corfs::archive::open_unmapped("corrupt.corfs"));
    CHECK(corfs::archive::open_unmapped(JA ".corfs").info().file_count == BIG + 6);
}

/* A collection: part.corfs (rows "big" and "dir", that part of test.corfs) and extra.corfs
 * (row "extra"). */
static void collection() {
    for (int mapped = 0; mapped < 2; mapped++) {
        corfs::archive c = mapped ? corfs::archive::open_collection_mapped("c.corfs.json")
                                  : corfs::archive::open_collection_unmapped("c.corfs.json");
        corfs::archive_info i = c.info();
        CHECK(!i.file_count && !i.archive_size && !i.case_insensitive);
        CHECK(c.stat("dir/b.txt")->size == 3);
        CHECK(!c.stat("a.txt"));
        CHECK(c.stat("extra")->kind == corfs::entry_kind::dir);
        CHECK(!c.stat("extra/none"));
        CHECK(names(c.list("big")).size() == BIG);
        auto x = c.open_file("extra/x.txt");
        CHECK(x && x->read_all() == "xx");
        if (mapped) {
            CHECK(x->data().size == 2);
        } else {
            CHECK_THROWS(CORFS_UNSUPPORTED, (void)x->data());
        }
    }
    CHECK_THROWS(CORFS_NOT_FOUND, (void)corfs::archive::open_collection_mapped("none.json"));
    CHECK_THROWS(CORFS_CORRUPT, (void)corfs::archive::open_collection_mapped("test.corfs"));
}

static void threads(const corfs::archive &a) {
    auto shared = a.open_file("dir/sub/c.txt");
    const std::string want = c_txt();
    std::atomic<int> bad{0};
    std::vector<std::thread> ts;
    for (int t = 0; t < 8; t++) {
        ts.emplace_back([&, t] {
            try {
                for (int i = 0; i < 200; i++) {
                    std::size_t k = static_cast<std::size_t>(t * 200 + i) % BIG;
                    auto f = a.open_file("big/" + big_name(k));
                    if (!f || f->read_all() != std::to_string(k)) {
                        bad++;
                    }
                    std::size_t off = static_cast<std::size_t>(i * 7 % 990);
                    char buf[10];
                    if (shared->read_at(off, buf, 10) != 10 ||
                        std::memcmp(buf, want.data() + off, 10) != 0) {
                        bad++;
                    }
                    // Each thread its own stream over its own file.
                    corfs::file_istream in(*a.open_file("dir/sub/c.txt"));
                    in.seekg(static_cast<std::streamoff>(off));
                    if (in.get() != static_cast<unsigned char>(want[off])) {
                        bad++;
                    }
                }
            } catch (...) {
                bad++;
            }
        });
    }
    for (auto &t : ts) {
        t.join();
    }
    CHECK(bad == 0);
}

static void remote(const char *url, const char *large_url) {
    std::optional<corfs::archive> opened;
    try {
        opened.emplace(corfs::archive::open_url(url));
    } catch (const corfs::error &e) {
        // A library built without URL support; the Rust side checks that this is the
        // build it expects.
        CHECK(e.code() == CORFS_UNSUPPORTED);
        std::printf("remote 0\n");
        return;
    }
    std::printf("remote 1\n");
    corfs::archive &a = *opened;
    CHECK(a.info().file_count == BIG + 6);
    CHECK(a.stat("a.txt")->size == 5);
    CHECK(!a.stat("nope"));
    CHECK(names(a.list("big")).size() == BIG);
    auto c = a.open_file("dir/sub/c.txt");
    CHECK(c && c->read_all() == c_txt());
    CHECK_THROWS(CORFS_UNSUPPORTED, (void)c->data());

    // Buffered stream: byte-by-byte reads must not turn into one request each (the
    // Rust side counts the requests).
    auto l = a.open_file("lines.txt");
    corfs::file_istream lin(std::move(*l));
    std::string line, joined;
    while (std::getline(lin, line)) {
        joined += line + ",";
    }
    CHECK(joined == "one,two,three,");

    // A file larger than the 64 KiB buffer, so reads and seeks cross refills.
    corfs::archive b = corfs::archive::open_url(large_url);
    const std::string want = large_bin();
    auto f = b.open_file("large.bin");
    corfs::file_istream in(std::move(*f));
    std::string got;
    for (int ch = in.get(); ch != std::char_traits<char>::eof(); ch = in.get()) {
        got.push_back(static_cast<char>(ch));
    }
    CHECK(got == want);
    in.clear();
    for (std::streamoff off : {70000, 10, 65535, 65536, 199999, 131072, 0}) {
        in.seekg(off);
        CHECK(in.tellg() == off);
        CHECK(in.get() == static_cast<unsigned char>(want[static_cast<std::size_t>(off)]));
    }
    in.seekg(100);
    std::string chunk(150000, '\0');
    in.read(&chunk[0], static_cast<std::streamsize>(chunk.size())); // larger than the buffer
    CHECK(in.gcount() == 150000 && chunk == want.substr(100, 150000));
    CHECK(in.tellg() == 150100);
    in.seekg(-10, std::ios::cur);
    char buf[20];
    in.read(buf, 20);
    CHECK(std::memcmp(buf, want.data() + 150090, 20) == 0);
    in.seekg(-5, std::ios::end);
    in.read(buf, 20);
    CHECK(in.gcount() == 5 && in.eof());
}

int main(int argc, char **argv) {
    if (argc != 3) {
        std::printf("usage: wrapper URL LARGE_URL\n");
        return 2;
    }
    try {
        corfs::archive a = corfs::archive::open_mapped("test.corfs");
        info_and_stat(a);
        files(a);
        streams(a);
        listings(a);
        threads(a);
        errors();
        unmapped();
        collection();
        threads(corfs::archive::open_unmapped("test.corfs"));
        moved_from(corfs::archive::open_mapped("test.corfs"));
        // A Japanese archive file name (UTF-8 on every OS).
        corfs::archive ja = corfs::archive::open_mapped(JA ".corfs");
        CHECK(ja.info().file_count == BIG + 6);
        remote(argv[1], argv[2]);
    } catch (const std::exception &e) {
        std::printf("FAILED: uncaught exception: %s\n", e.what());
        failures++;
    }
    std::puts(failures == 0 ? "ok" : "FAILED");
    return failures == 0 ? 0 : 1;
}
