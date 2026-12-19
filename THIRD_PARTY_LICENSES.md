# Third-Party Licenses

`diffed` itself is licensed under the [MIT License](LICENSE).

Compiled `diffed` binaries embed third-party font assets and syntax definitions.
This document indexes those bundled/embedded third-party components and links to
verbatim license texts stored in [`LICENSES/`](LICENSES/).

## Bundled Assets

| Asset | Version | License | Upstream | Notice File |
| :--- | :--- | :--- | :--- | :--- |
| Liberation Mono (`Regular`, `Bold`) | Liberation Fonts 2.x | SIL Open Font License 1.1 (`OFL-1.1`) | https://github.com/liberationfonts/liberation-fonts | [`LICENSES/OFL-1.1-Liberation.txt`](LICENSES/OFL-1.1-Liberation.txt) |

*Trademark / Reserved Font Name note:* "Liberation" is a Reserved Font Name of
Red Hat, Inc. per the SIL OFL 1.1 license. The font files are bundled unmodified.

## Embedded Asset Packages (via Crate Dependencies)

| Crate | Embedded Data | License | Upstream |
| :--- | :--- | :--- | :--- |
| `syntect` (`5.3`) | Default Sublime TextMate syntax definitions & themes (`default-fancy`) | MIT (crate) / various upstream permissive grammar notices | https://github.com/trishume/syntect |

## Direct Crate Dependencies

Direct dependencies are declared in the workspace manifest [`Cargo.toml`](Cargo.toml)
(`gpui`, `gix`, `imara-diff`, `image`, `imagesize`, `smallvec`, `syntect`, `notify`,
`blake3`, `ignore`, `clap`, `thiserror`, `time`, plus platform-conditional `objc2-*` on
macOS and `embed-resource` on Windows).

To generate a complete version-pinned transitive license inventory for release
artifacts, run:

```bash
cargo metadata --format-version 1 --locked
```

(Or use `cargo-about` / `cargo-deny` against `Cargo.lock` during release packaging.)
