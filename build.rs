//! Build script.

fn main() {
    // `erlay` is the short-id feature and does not pull minisketch, so it no
    // longer conflicts with rocksdb's clang-sys. cargo-semver-checks builds
    // every feature at once.
}
