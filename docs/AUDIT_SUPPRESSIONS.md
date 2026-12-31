# Cargo audit suppressions (`blvm-node`)

Single source of **`ignore`** IDs is **`.cargo/audit.toml`**. CI runs plain **`cargo audit`** from this repo root (no duplicate **`--ignore`** flags in workflows).

The ignore list is empty. The live graph uses iroh 1.0.0, hickory-proto 0.26.3, and quinn-proto 0.11.19. `cargo audit` reports no vulnerabilities with that empty list.

## Review procedure (B2 / B′)

1. Run **`cargo audit`** and capture full output.
2. For each remaining **`RUSTSEC-*`**, run **`cargo tree -i <crate>`** (crate name from the advisory output) and record the path in the bump PR.
3. Add an ignore only when no patched release is available, and document the reason next to that ID.

**Note:** `cargo audit` may also print **warnings** (unmaintained / unsound) that are **not** in **`audit.toml`**; treat those separately.

## Suppression table

| Advisory ID | Subject (short) | Notes / typical dependency path | Exit criterion | Last reviewed |
|---------------|-----------------|-----------------------------------|----------------|---------------|
| — | none | Ignore list is empty. | Keep `cargo audit` clean without ignores. | 2026-12-31 |

**Owner:** Bitcoin Commons maintainers / release sheriffs for **`blvm-node`**.

Track **B** / **B′** (temporary **`cargo audit`** policy and suppressions narrative) stays with security maintainers; this repo keeps reasons in **`Cargo.toml`** comments and this table — use **`cargo tree`** and upstream advisories when re-verifying suppressions.
