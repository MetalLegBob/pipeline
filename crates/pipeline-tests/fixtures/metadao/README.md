# MetaDAO programs for the strategy-metadao tests

`tests/metadao.rs` trades through MetaDAO's real futarchy and conditional vault programs.
These are their binaries, built from source:

| File | Program ID | SHA-256 |
|---|---|---|
| `futarchy.so` | `FUTARELBfJfQ8RDGhg1wdhddq1odMAJUePHFuBYfUxKq` | `61331aa282569e24b922cc2e4f4122c7f37a2851b49cf64f041eb310c575b9d4` |
| `conditional_vault.so` | `VLTX1ishMBbcX3rdBWGssxawAo1Q2X2qxYFYqiGodVg` | `3762fbc37ee029efa37a2e6c4306f092a0002ff1055e5214712d8fe9b16aaa6d` |

Source: <https://github.com/metaDAOproject/programs> at commit
`594f8fdd9ea60617822276cc09972e7074fd8a53`, built with `cargo-build-sbf` 4.6.0 and platform
tools v1.57 (the version that repository pins):

```sh
cargo build-sbf --tools-version v1.57 --manifest-path programs/conditional_vault/Cargo.toml
cargo build-sbf --tools-version v1.57 --manifest-path programs/futarchy/Cargo.toml
```

The tests also pass with `futarchy.so` replaced by the futarchy v0.6.1 binary that
[blueshift-gg/beethoven](https://github.com/blueshift-gg/beethoven) tests against
(`fixtures/swap/futarchy/futarchy.so`).

MetaDAO's programs are under the Business Source License 1.1; these copies are here only to
test against.
