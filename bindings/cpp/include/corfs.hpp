/*
 * corfs.hpp - header-only C++17 wrapper over the C ABI in corfs.h (libcorfs_c).
 *
 * Needs C++17 or later, the C++ standard library and corfs.h; link libcorfs_c as for
 * C. Everything is in namespace corfs. The rules of corfs.h apply unchanged; this
 * comment only states what the wrapper adds.
 *
 * Errors. Looking up a path that is not there is a normal outcome, not an error:
 *   archive::stat and archive::open_file return an empty std::optional. Every other
 *   failure throws corfs::error, which carries the corfs_status code (compare it with
 *   the CORFS_* constants) and the library's message. That includes archive::list on
 *   a path that is not a directory: a listing is asked for a directory the caller
 *   expects to exist, and throwing keeps `for (auto& e : a.list("dir"))` usable.
 *   There is no non-throwing variant; call the C ABI directly for that.
 *
 * Handles. archive, file and listing own one C handle each: movable, not copyable.
 *   A moved-from object holds no handle; using it throws corfs::error with
 *   CORFS_INVALID_ARGUMENT (the C ABI checks for NULL), it does not crash. A file
 *   or listing keeps its archive alive, so the archive object may be destroyed
 *   first. archive is deliberately not copyable either: nothing needs a second
 *   owner (files and listings already hold the archive), and sharing between
 *   threads works through `const archive&`; wrap it in std::shared_ptr if shared
 *   ownership is wanted.
 *
 * Threads. As in the C ABI: an archive and a file may be used from any number of
 *   threads at once through const references (file::read_at has no position). A
 *   listing, its iterators and a file_istream / file_streambuf have a position and
 *   are used by one thread at a time. Moving or destroying an object must not
 *   overlap with other uses of it.
 *
 * Collections. archive::open_collection_* open a CORFS collection (several archives
 *   read as one through a manifest; see "Collections" in corfs.h) as an ordinary
 *   archive object. A broken collection (a missing or mismatched archive) throws
 *   corfs::error with CORFS_CORRUPT from the call that first needs that archive.
 *
 * Zero-copy. file::data() points into the archive's mapping (archive::open_mapped
 *   and archive::open_collection_mapped only)
 *   and stays valid while the file object lives and is not moved from (moving the
 *   file moves the right to the bytes; the pointer itself stays valid in the new
 *   owner). data() cannot be called on a temporary file, which rules out the most
 *   common dangling case at compile time; the rest is up to the caller.
 *
 * ABI version. The archive::open* functions check corfs_abi_version()
 *   against CORFS_ABI_VERSION and throw (CORFS_UNSUPPORTED) on a mismatch. Every
 *   other object comes from an archive, so this covers all use without a global
 *   initialiser, and the check costs nothing next to opening an archive.
 */
#ifndef CORFS_HPP
#define CORFS_HPP

#include "corfs.h"

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <ios>
#include <istream>
#include <iterator>
#include <limits>
#include <memory>
#include <optional>
#include <stdexcept>
#include <streambuf>
#include <string>
#include <string_view>
#include <utility>

#if __has_include(<version>)
#include <version>
#endif
#ifdef __cpp_lib_span
#include <span>
#endif

namespace corfs {

/* Every failure except "not found" from a lookup. */
class error : public std::runtime_error {
public:
    error(corfs_status code, const std::string &message)
        : std::runtime_error(message), code_(code) {}
    corfs_status code() const noexcept { return code_; }

private:
    corfs_status code_;
};

enum class entry_kind : std::int32_t { file = CORFS_KIND_FILE, dir = CORFS_KIND_DIR };

/* What archive::list returns. */
enum class list_kinds : std::int32_t {
    files = CORFS_LIST_FILES,
    dirs = CORFS_LIST_DIRS,
    all = CORFS_LIST_ALL, /* files first, then subdirectories */
};

struct archive_info {
    /* Empty for a collection (counting would open every archive). */
    std::optional<std::uint64_t> file_count;
    std::optional<std::uint64_t> archive_size;
    bool case_insensitive; /* paths are stored in lower case, looked up ignoring ASCII case */
};

struct stat_info {
    entry_kind kind;
    std::uint64_t size; /* 0 for a directory */
};

/* One entry of a listing. The name is owned (copied out of the C iterator), so an
 * entry may be kept after the listing moves on. */
struct entry {
    entry_kind kind;
    std::string name; /* as stored in the archive, not the full path */
    std::uint64_t size; /* 0 for a directory */
};

/* Borrowed bytes of a local file; see "Zero-copy" above. */
struct bytes_view {
    const std::byte *data; /* must not be dereferenced when size is 0 */
    std::size_t size;
};

namespace detail {

[[noreturn]] inline void raise(corfs_status st, const char *fallback = nullptr) {
    // Read the per-thread message right away: any later corfs_* call replaces it.
    // It is "" for a not-found entry, which callers here turn into their own text.
    const char *msg = corfs_last_error();
    if (*msg == '\0' && fallback != nullptr) {
        msg = fallback;
    }
    if (*msg == '\0') {
        throw error(st, "corfs error " + std::to_string(st));
    }
    throw error(st, msg);
}

inline void check(corfs_status st) {
    if (st != CORFS_OK) {
        raise(st);
    }
}

/* true if found, false for CORFS_NOT_FOUND, throws otherwise. */
inline bool found(corfs_status st) {
    if (st == CORFS_NOT_FOUND) {
        return false;
    }
    check(st);
    return true;
}

inline void check_abi() {
    std::uint32_t v = corfs_abi_version();
    if (v != CORFS_ABI_VERSION) {
        throw error(CORFS_UNSUPPORTED, "libcorfs_c has ABI version " + std::to_string(v) +
                                           ", corfs.hpp was built for " +
                                           std::to_string(CORFS_ABI_VERSION));
    }
}

// unique_ptr gives the move-only semantics and the "moved-from is NULL" state that
// the C ABI already turns into CORFS_INVALID_ARGUMENT.
struct archive_close {
    void operator()(corfs_archive *p) const noexcept { corfs_archive_close(p); }
};
struct file_close {
    void operator()(corfs_file *p) const noexcept { corfs_file_close(p); }
};
struct dir_close {
    void operator()(corfs_dir *p) const noexcept { corfs_dir_close(p); }
};

} // namespace detail

class file_streambuf;

/* An open file inside an archive. */
class file {
public:
    std::uint64_t size() const {
        std::uint64_t n = 0;
        detail::check(corfs_file_size(h_.get(), &n));
        return n;
    }

    /* Copies min(len, size() - offset) bytes at `offset` into `buf` and returns that
     * count (0 at or past the end). For a remote archive each call is one HTTP
     * request; read through file_istream to get buffering. */
    std::size_t read_at(std::uint64_t offset, void *buf, std::size_t len) const {
        std::size_t n = 0;
        detail::check(corfs_file_read_at(h_.get(), offset, buf, len, &n));
        return n;
    }

    /* The whole file. One read_at call, so one request for a remote file. */
    std::string read_all() const {
        std::uint64_t n = size();
        std::string s;
        if (n > s.max_size()) {
            throw std::length_error("corfs: file too large for std::string");
        }
        s.resize(static_cast<std::size_t>(n));
        std::size_t got = read_at(0, s.data(), s.size());
        // read_at returns exactly min(len, size); anything else would be a library bug.
        if (got != s.size()) {
            throw error(CORFS_INTERNAL_ERROR, "corfs: short read");
        }
        return s;
    }

    /* Zero-copy view of a file of a memory-mapped archive (archive::open_mapped); throws
     * CORFS_UNSUPPORTED for one opened by URL or unmapped.
     * Not callable on an rvalue: the bytes would outlive their owner. */
    bytes_view data() const & {
        const std::uint8_t *p = nullptr;
        std::size_t n = 0;
        detail::check(corfs_file_data(h_.get(), &p, &n));
        return {reinterpret_cast<const std::byte *>(p), n};
    }
    bytes_view data() const && = delete;

#ifdef __cpp_lib_span
    std::span<const std::byte> span() const & {
        bytes_view v = data();
        // A span over a pointer that must not be dereferenced is still a valid empty
        // span only if the pointer is null, so do not pass it on for size 0.
        return v.size == 0 ? std::span<const std::byte>() : std::span(v.data, v.size);
    }
    std::span<const std::byte> span() const && = delete;
#endif

private:
    friend class archive;
    friend class file_streambuf;
    explicit file(corfs_file *h) noexcept : h_(h) {}
    std::unique_ptr<corfs_file, detail::file_close> h_;
};

/* An input range over one directory's entries; see archive::list. Iterating reads
 * the index in batches, so memory stays bounded for directories of any size. A
 * listing can be iterated once (begin() may be called only once). */
class listing {
public:
    class iterator {
    public:
        using iterator_category = std::input_iterator_tag;
        using value_type = entry;
        using difference_type = std::ptrdiff_t;
        using pointer = const entry *;
        using reference = const entry &;

        iterator() noexcept = default;
        reference operator*() const noexcept { return l_->cur_; }
        pointer operator->() const noexcept { return &l_->cur_; }
        iterator &operator++() {
            l_->advance();
            return *this;
        }
        /* Returns a copy of the entry it moved past (input iterator rules). */
        entry operator++(int) {
            entry e = l_->cur_;
            l_->advance();
            return e;
        }
        friend bool operator==(const iterator &a, const iterator &b) noexcept {
            return a.at_end() == b.at_end();
        }
        friend bool operator!=(const iterator &a, const iterator &b) noexcept {
            return !(a == b);
        }

    private:
        friend class listing;
        explicit iterator(listing *l) noexcept : l_(l) {}
        bool at_end() const noexcept { return l_ == nullptr || l_->done_; }
        listing *l_ = nullptr;
    };

    /* The first entry is fetched here, so errors from it throw from begin(). */
    iterator begin() {
        if (!started_) {
            started_ = true;
            advance();
        }
        return iterator(this);
    }
    iterator end() noexcept { return iterator(); }

private:
    friend class archive;
    explicit listing(corfs_dir *h) noexcept : h_(h) {}

    void advance() {
        std::int32_t kind = CORFS_KIND_NONE;
        const char *name = nullptr;
        std::size_t len = 0;
        std::uint64_t size = 0;
        detail::check(corfs_dir_next(h_.get(), &kind, &name, &len, &size));
        if (kind != CORFS_KIND_FILE && kind != CORFS_KIND_DIR) {
            done_ = true;
            // Free the C iterator now rather than when the listing goes away.
            h_.reset();
            return;
        }
        cur_.kind = static_cast<entry_kind>(kind);
        // assign reuses the string's buffer, so a long listing does not allocate
        // per entry once names stop growing.
        cur_.name.assign(name, len);
        cur_.size = size;
    }

    std::unique_ptr<corfs_dir, detail::dir_close> h_;
    entry cur_{entry_kind::file, std::string(), 0};
    bool started_ = false;
    bool done_ = false;
};

class archive {
public:
    /* A local archive, memory-mapped: fastest on a local disk, file::data() works. On
     * a network file system use open_unmapped. `path` is UTF-8 on every OS. */
    [[nodiscard]] static archive open_mapped(std::string_view path) {
        detail::check_abi();
        corfs_archive *h = nullptr;
        detail::check(corfs_archive_open_mapped(path.data(), path.size(), &h));
        return archive(h);
    }

    /* A local-path archive read with positioned reads instead of a mapping: for
     * archives on network file systems, where a failed read then throws instead of
     * killing the process. See corfs_archive_open_unmapped for the differences. */
    [[nodiscard]] static archive open_unmapped(std::string_view path) {
        detail::check_abi();
        corfs_archive *h = nullptr;
        detail::check(corfs_archive_open_unmapped(path.data(), path.size(), &h));
        return archive(h);
    }

    /* An archive over HTTP(S) Range requests. CORFS_UNSUPPORTED in a library built
     * without URL support. */
    [[nodiscard]] static archive open_url(std::string_view url) {
        detail::check_abi();
        corfs_archive *h = nullptr;
        detail::check(corfs_archive_open_url(url.data(), url.size(), &h));
        return archive(h);
    }

    /* A collection from the manifest file at `path` (UTF-8 on every OS), its archives
     * memory-mapped (file::data() works) or read with positioned reads. */
    [[nodiscard]] static archive open_collection_mapped(std::string_view path) {
        detail::check_abi();
        corfs_archive *h = nullptr;
        detail::check(corfs_collection_open_mapped(path.data(), path.size(), &h));
        return archive(h);
    }

    [[nodiscard]] static archive open_collection_unmapped(std::string_view path) {
        detail::check_abi();
        corfs_archive *h = nullptr;
        detail::check(corfs_collection_open_unmapped(path.data(), path.size(), &h));
        return archive(h);
    }

    /* A collection from the manifest at `url`. CORFS_UNSUPPORTED in a library built
     * without URL support. */
    [[nodiscard]] static archive open_collection_url(std::string_view url) {
        detail::check_abi();
        corfs_archive *h = nullptr;
        detail::check(corfs_collection_open_url(url.data(), url.size(), &h));
        return archive(h);
    }

    archive_info info() const {
        std::uint64_t files = 0, size = 0;
        std::int32_t ci = 0;
        detail::check(corfs_archive_info(h_.get(), &files, &size, &ci));
        auto known = [](std::uint64_t v) -> std::optional<std::uint64_t> {
            if (v == CORFS_UNKNOWN) {
                return std::nullopt;
            }
            return v;
        };
        return {known(files), known(size), ci != 0};
    }

    /* Paths use '/' and no leading '/'; "" is the root directory. */
    [[nodiscard]] std::optional<stat_info> stat(std::string_view path) const {
        std::int32_t kind = CORFS_KIND_NONE;
        std::uint64_t size = 0;
        if (!detail::found(corfs_stat(h_.get(), path.data(), path.size(), &kind, &size))) {
            return std::nullopt;
        }
        return stat_info{static_cast<entry_kind>(kind), size};
    }

    /* Empty if there is no file at `path` (also when it is a directory). */
    [[nodiscard]] std::optional<file> open_file(std::string_view path) const {
        corfs_file *h = nullptr;
        if (!detail::found(corfs_file_open(h_.get(), path.data(), path.size(), &h))) {
            return std::nullopt;
        }
        return file(h);
    }

    /* The immediate children of `dir`: files, then subdirectories, each group in the
     * archive's key order. Throws CORFS_NOT_FOUND if `dir` is not a directory. */
    [[nodiscard]] listing list(std::string_view dir = {},
                               list_kinds kinds = list_kinds::all) const {
        return open_listing(dir, kinds, {}, CORFS_KIND_NONE);
    }

    /* Resumes a listing right after the entry (`after_kind`, `after_name`) that an
     * earlier listing of the same directory returned; it need not still exist. An
     * empty `after_name` throws CORFS_INVALID_ARGUMENT when iteration starts. */
    [[nodiscard]] listing list(std::string_view dir, list_kinds kinds,
                               entry_kind after_kind, std::string_view after_name) const {
        return open_listing(dir, kinds, after_name, static_cast<std::int32_t>(after_kind));
    }

private:
    explicit archive(corfs_archive *h) noexcept : h_(h) {}

    listing open_listing(std::string_view dir, list_kinds kinds, std::string_view after,
                         std::int32_t after_kind) const {
        corfs_dir *h = nullptr;
        corfs_status st =
            corfs_dir_open(h_.get(), dir.data(), dir.size(), static_cast<std::int32_t>(kinds),
                           after.data(), after.size(), after_kind, &h);
        if (st != CORFS_OK) {
            // The C ABI leaves the message empty for not-found; name the path instead.
            detail::raise(st, st == CORFS_NOT_FOUND
                                  ? ("not a directory: " + std::string(dir)).c_str()
                                  : nullptr);
        }
        return listing(h);
    }

    std::unique_ptr<corfs_archive, detail::archive_close> h_;
};

/* A seekable read-only std::streambuf over a file, which it owns. A local file is
 * exposed in place (its mapping is the get area: no copy, no reads). A remote file
 * is read through a buffer of up to 64 KiB, because each read_at is one HTTP request;
 * a read larger than the buffer goes straight into the caller's memory. Seeking is
 * possible within [0, size]. A failed read (e.g. a network error) throws
 * corfs::error out of the streambuf; std::istream turns that into badbit, and
 * rethrows it if exceptions(std::ios::badbit) is set. */
class file_streambuf : public std::streambuf {
public:
    explicit file_streambuf(file f) : file_(std::move(f)), size_(file_.size()) {
        const std::uint8_t *p = nullptr;
        std::size_t n = 0;
        corfs_status st = corfs_file_data(file_.h_.get(), &p, &n);
        if (st == CORFS_OK) {
            // The get area is read-only in practice: putback only moves gptr, and
            // pbackfail (which could write) is not overridden, so the const_cast never
            // leads to a write into the mapping. A null area for size 0, because the
            // pointer must not be used then.
            char *b = n == 0 ? nullptr : const_cast<char *>(reinterpret_cast<const char *>(p));
            setg(b, b, b == nullptr ? b : b + n);
        } else if (st == CORFS_UNSUPPORTED) {
            // Remote: buffered. Small files get a buffer of their own size.
            cap_ = static_cast<std::size_t>(std::min<std::uint64_t>(size_, kBuffer));
        } else {
            detail::raise(st);
        }
    }

    // The get area points into this object's own buffer or file; a copied or moved
    // streambuf would be tied to the original's, so neither is offered.
    file_streambuf(const file_streambuf &) = delete;
    file_streambuf &operator=(const file_streambuf &) = delete;

protected:
    int_type underflow() override {
        if (gptr() < egptr()) {
            return traits_type::to_int_type(*gptr());
        }
        std::uint64_t next = position();
        if (cap_ == 0 || next >= size_) {
            return traits_type::eof(); // mapped files are whole in the get area
        }
        if (!buf_) {
            buf_.reset(new char[cap_]);
        }
        std::size_t n = file_.read_at(next, buf_.get(), cap_);
        pos_ = next;
        setg(buf_.get(), buf_.get(), buf_.get() + n);
        return n == 0 ? traits_type::eof() : traits_type::to_int_type(*gptr());
    }

    std::streamsize xsgetn(char *s, std::streamsize count) override {
        std::streamsize done = 0;
        while (done < count) {
            std::streamsize avail = egptr() - gptr();
            if (avail > 0) {
                std::streamsize k = std::min(avail, count - done);
                std::memcpy(s + done, gptr(), static_cast<std::size_t>(k));
                // setg, not gbump: gbump takes an int, too small for a large mapping.
                setg(eback(), gptr() + k, egptr());
                done += k;
                continue;
            }
            std::uint64_t next = position();
            if (cap_ == 0 || next >= size_) {
                break;
            }
            std::size_t want = static_cast<std::size_t>(count - done);
            if (want >= cap_) {
                // A request of its own instead of several buffer-sized ones.
                std::size_t n = file_.read_at(next, s + done, want);
                pos_ = next + n;
                setg(buf_.get(), buf_.get(), buf_.get());
                done += static_cast<std::streamsize>(n);
                if (n == 0) {
                    break;
                }
            } else if (traits_type::eq_int_type(underflow(), traits_type::eof())) {
                break;
            }
        }
        return done;
    }

    std::streamsize showmanyc() override {
        std::uint64_t cur = position();
        if (cur >= size_) {
            return -1;
        }
        return static_cast<std::streamsize>(std::min<std::uint64_t>(
            size_ - cur, static_cast<std::uint64_t>(std::numeric_limits<std::streamsize>::max())));
    }

    pos_type seekoff(off_type off, std::ios_base::seekdir dir,
                     std::ios_base::openmode which = std::ios_base::in) override {
        const pos_type fail = pos_type(off_type(-1));
        if (!(which & std::ios_base::in)) {
            return fail;
        }
        std::uint64_t base = dir == std::ios_base::beg   ? 0
                             : dir == std::ios_base::cur ? position()
                                                         : size_;
        // Checked arithmetic: the target must land in [0, size].
        std::uint64_t target;
        if (off < 0) {
            std::uint64_t back = static_cast<std::uint64_t>(-(off + 1)) + 1;
            if (back > base) {
                return fail;
            }
            target = base - back;
        } else {
            std::uint64_t fwd = static_cast<std::uint64_t>(off);
            if (fwd > size_ - base) {
                return fail;
            }
            target = base + fwd;
        }
        if (target > static_cast<std::uint64_t>(std::numeric_limits<off_type>::max())) {
            return fail;
        }
        std::uint64_t window = static_cast<std::uint64_t>(egptr() - eback());
        if (target >= pos_ && target - pos_ <= window) {
            // Inside what is already in memory (always so for a mapped file).
            setg(eback(), eback() + (target - pos_), egptr());
        } else {
            pos_ = target;
            setg(buf_.get(), buf_.get(), buf_.get());
        }
        return pos_type(static_cast<off_type>(target));
    }

    pos_type seekpos(pos_type pos,
                     std::ios_base::openmode which = std::ios_base::in) override {
        return seekoff(off_type(pos), std::ios_base::beg, which);
    }

private:
    static constexpr std::size_t kBuffer = 64 * 1024;

    /* Offset in the file of gptr(). */
    std::uint64_t position() const noexcept {
        return pos_ + static_cast<std::uint64_t>(gptr() - eback());
    }

    file file_;
    std::uint64_t size_;
    std::uint64_t pos_ = 0; /* offset in the file of eback() */
    std::size_t cap_ = 0;   /* buffer size; 0 for a mapped file */
    std::unique_ptr<char[]> buf_;
};

namespace detail {
// Base-from-member: the streambuf must be constructed before std::istream gets it.
struct streambuf_holder {
    explicit streambuf_holder(file f) : buf(std::move(f)) {}
    file_streambuf buf;
};
} // namespace detail

/* A std::istream over a file it owns: getline, read, seekg, tellg and so on. Not
 * movable (std::istream keeps a pointer to the streambuf inside this object); C++17
 * guaranteed copy elision still allows returning one from a function by value. */
class file_istream : private detail::streambuf_holder, public std::istream {
public:
    explicit file_istream(file f)
        : detail::streambuf_holder(std::move(f)), std::istream(&this->buf) {}
    file_istream(file_istream &&) = delete;
    file_istream &operator=(file_istream &&) = delete;
};

} // namespace corfs

#endif /* CORFS_HPP */
