# Frozen email HTML

These synthetic HTML files are the reviewed baseline for the `email-ui` revision
pinned in `crates/siftwire/Cargo.toml`.

Run the mapper's assertions from the repository root after updating the pinned
shared renderer to an approved layout revision:

```bash
mise exec -- cargo test --locked -p siftwire --bin siftwire runner::email::tests
```

| Fixture | Distinct coverage | Bytes | SHA-256 |
| --- | --- | ---: | --- |
| `rich-evening.html` | Existing rich test: releases, news, both sports groups, health, empty-link spans, one image, Chicago date rollover and CDT | 12038 | `ffb0b025cfd5bcea1ade0e029117b49a61a3260c718ae1c4a76eae60cc606239` |
| `morning-escaped-images.html` | Morning/JST rollover, interleaved input regrouping, plural counts, all HTML escape characters, section/outlet fallbacks, three supplied images with only the first two displayed | 12157 | `e7f72bbace631a33681a0d4eff36d209d70207a68fc86d00be8e03a9d0725755` |
| `empty-noon.html` | Noon selects Evening; zero counts; no content sections or health notice | 5378 | `81c7ee1c2ee6e8eea96079422b08396ee52c75642f9c4af3cbc5863c445a3532` |
| `unknown-sports-morning.html` | Before noon selects Morning; unknown sports status counts but leaves an empty Sports wrapper | 6041 | `c97c7241f1262179a6679b693672a6a191d2f07d5db4f850bb523b2da8227352` |

Mapper assertions compare rendered HTML byte-for-byte against these files. The
HTML is browser-ready; external image hosts are synthetic and may not load. This
is a byte-parity receipt, not an email-client compatibility or live-delivery
claim. The empty fixture exercises the HTML renderer directly; delivery
preparation still returns an empty HTML body when the complete message is
`NO_REPLY`.

The formatter excludes these HTML files because whitespace is part of the
asserted output. Intentional visual changes need a new reviewed baseline; do not
update the files merely to make a failing migration test pass.
