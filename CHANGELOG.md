# Changelog

## [0.13.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.12.0...jibs-v0.13.0) (2026-12-18)


### ⚠ BREAKING CHANGES

* **jibs:** dumps are format v7. Older jibs can't load them; upgrade the loading side first. This version still loads v6 dumps, but no longer v5. The protocol version is 7.
* **jibs:** a `localhost` MySQL URL without a port no longer connects over TCP. It needs the server's Unix socket; for TCP, use `127.0.0.1` or give the port.

### Features

* **jibs:** connect to localhost through the socket; clearer connection errors ([#64](https://github.com/cresset-tools/jibs/issues/64)) ([c833f7a](https://github.com/cresset-tools/jibs/commit/c833f7a6d8f56d21a74d0dd956193fd09195d28f))


### Bug Fixes

* **jibs:** create views as views instead of copying them into tables ([#65](https://github.com/cresset-tools/jibs/issues/65)) ([eb70ec0](https://github.com/cresset-tools/jibs/commit/eb70ec0a98ae491a4741eb09c6a809ee826438db))

## [0.12.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.11.1...jibs-v0.12.0) (2026-12-03)


### ⚠ BREAKING CHANGES

* **jibs:** the .jibsdump format is now v6. Dumps written by this version cannot be loaded by older jibs; upgrade the loading side first. This version still loads v5 dumps, but no longer v4.

### Bug Fixes

* **jibs:** keep column defaults, comments and key order in copied tables ([#62](https://github.com/cresset-tools/jibs/issues/62)) ([a8f44ad](https://github.com/cresset-tools/jibs/commit/a8f44ad532456f71ed53716cf2245b58f71237fa))

## [0.11.1](https://github.com/cresset-tools/jibs/compare/jibs-v0.11.0...jibs-v0.11.1) (2026-11-22)


### Bug Fixes

* **jibs:** update url to 2.5.9 for RUSTSEC-2026-0592 ([b8317da](https://github.com/cresset-tools/jibs/commit/b8317daad278056d4ccbe9af563b7492bad20ce6))

## [0.11.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.10.0...jibs-v0.11.0) (2026-11-22)


### ⚠ BREAKING CHANGES

* **jibs:** the .jibsdump format is now v5. Dumps written by this version cannot be loaded by older jibs; upgrade the loading side first. This version still loads v4 dumps, but no longer v3.

### Features

* **jibs:** --keep-tables loads an import into the tables that exist ([00a72a5](https://github.com/cresset-tools/jibs/commit/00a72a5487b6ddab4edb234bb49d2fde4bf1d80a))


### Bug Fixes

* **jibs:** carry AUTO_INCREMENT counters through import and load ([f87c944](https://github.com/cresset-tools/jibs/commit/f87c944e496a17c90b43b6ed32a7ac7432359bde))
* **jibs:** create tables an aggregate reaches without finding rows ([69dac51](https://github.com/cresset-tools/jibs/commit/69dac51dd35cac998f60111ca45f7094a1810bbe))
* **jibs:** keep {unique()} unique across the queries of one import ([d1ee065](https://github.com/cresset-tools/jibs/commit/d1ee065334d441da710edda45493dcbb3ae60234))
* **jibs:** read table options of a view without panicking ([8920af3](https://github.com/cresset-tools/jibs/commit/8920af340746778eeec47b8a699d2484e2efe6fd))
* **jibs:** recreate source triggers after import and load ([5f13b31](https://github.com/cresset-tools/jibs/commit/5f13b3153f1155bdd946a7be3316dde7742316b9))

## [0.10.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.9.1...jibs-v0.10.0) (2026-11-19)


### Features

* **jibs:** keep the uploaded server in the remote user's cache directory ([4af5009](https://github.com/cresset-tools/jibs/commit/4af500938510011d70cea295ee912a1ac5bb763d))

## [0.9.1](https://github.com/cresset-tools/jibs/compare/jibs-v0.9.0...jibs-v0.9.1) (2026-11-19)


### Bug Fixes

* **jibs:** build the macOS release binary on macos-15 ([d786637](https://github.com/cresset-tools/jibs/commit/d786637c6bb0ec744309dc0458fe7a076a6eb095))

## [0.9.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.8.0...jibs-v0.9.0) (2026-11-18)


### ⚠ BREAKING CHANGES

* a later anonymize block no longer removes earlier rules for columns it does not name.

### Features

* `import <path>` looks files up in an import search path ([#46](https://github.com/cresset-tools/jibs/issues/46)) ([ed1c0d8](https://github.com/cresset-tools/jibs/commit/ed1c0d8ab8afc7f85f64fb4771bd086f778b49ca))
* anonymize blocks override per column, not per table ([#44](https://github.com/cresset-tools/jibs/issues/44)) ([9a60058](https://github.com/cresset-tools/jibs/commit/9a60058f9037599589cfdff0379f1021c9b10d96))

## [0.8.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.7.0...jibs-v0.8.0) (2026-11-18)


### ⚠ BREAKING CHANGES

* the .jibsdump format is now v4. Dumps written by this version cannot be loaded by jibs 0.7 or older; upgrade the loading side first. This version still loads v3 dumps.

### Features

* conditional anonymize with `anonymize <table> where "..."` ([#37](https://github.com/cresset-tools/jibs/issues/37)) ([183baf7](https://github.com/cresset-tools/jibs/commit/183baf7d06f76c48d3310e9756f02827d9c4d592))
* restore preserved rows by a unique key with `preserve t match unique` / `match key (...)` ([#43](https://github.com/cresset-tools/jibs/issues/43)) ([8aa740a](https://github.com/cresset-tools/jibs/commit/8aa740a206fc2335d2ccf2b6813bef5e90ca65a9))


### Bug Fixes

* **jibs:** update locked dependencies ([27e1db9](https://github.com/cresset-tools/jibs/commit/27e1db9c7e3a5a57f49dd72a8e70e92d5bf684c3))

## [0.7.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.6.0...jibs-v0.7.0) (2026-11-09)


### Features

* load a dump from stdin and add dump format version compatibility checks ([#36](https://github.com/cresset-tools/jibs/issues/36)) ([3bcc919](https://github.com/cresset-tools/jibs/commit/3bcc919d15e3f17736a48ad02e46aafa6dc144d9))
* merge `get` results into existing tables instead of recreating them ([#34](https://github.com/cresset-tools/jibs/issues/34)) ([d0c14bd](https://github.com/cresset-tools/jibs/commit/d0c14bdd95e378465b2dd11d2edd1cd0ecd3ec1b))

## [0.6.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.5.0...jibs-v0.6.0) (2026-07-11)


### Features

* load a dump from an http(s) URL ([#30](https://github.com/cresset-tools/jibs/issues/30)) ([dbf2ffd](https://github.com/cresset-tools/jibs/commit/dbf2ffd022e43fdaf234755cf5e256f2b356c0ca))

## [0.5.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.4.0...jibs-v0.5.0) (2026-07-07)


### Features

* add .jibsdump export/load with parallel loader ([#26](https://github.com/cresset-tools/jibs/issues/26)) ([d17f3ba](https://github.com/cresset-tools/jibs/commit/d17f3ba1c86932498eb02b1a5a736eed296b659d))


### Bug Fixes

* preserve indexes, collation, table options and foreign keys on load ([#28](https://github.com/cresset-tools/jibs/issues/28)) ([7a2a0b1](https://github.com/cresset-tools/jibs/commit/7a2a0b1a696ff9229494b9ab7781921f1a3eaab5))

## [0.4.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.3.0...jibs-v0.4.0) (2026-07-06)


### Features

* publish container images to GHCR on release ([#24](https://github.com/cresset-tools/jibs/issues/24)) ([a974a68](https://github.com/cresset-tools/jibs/commit/a974a6885cb8e78f9d618979ae569a19be25fac5))

## [0.3.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.2.1...jibs-v0.3.0) (2026-07-06)


### Features

* sign release archives with Sigstore for bougie's verified prefetch ([f8e1921](https://github.com/cresset-tools/jibs/commit/f8e1921502ba65df82b8b57f6bc777ee127c6047))
* sign release archives with Sigstore for bougie's verified prefetch ([f2a2a68](https://github.com/cresset-tools/jibs/commit/f2a2a68b81a9c7780ebcec228fd5001c118736d8))

## [0.2.1](https://github.com/cresset-tools/jibs/compare/jibs-v0.2.0...jibs-v0.2.1) (2026-07-06)


### Bug Fixes

* define the dist cargo profile used by release builds ([de0220b](https://github.com/cresset-tools/jibs/commit/de0220bb560b76a7e0c25850e1e4ef68055f9969))
* define the dist cargo profile used by release builds ([ad934f8](https://github.com/cresset-tools/jibs/commit/ad934f81e9fbdbdd05c9ac04148fa0011dccb9e6))

## [0.2.0](https://github.com/cresset-tools/jibs/compare/jibs-v0.1.0...jibs-v0.2.0) (2026-07-06)


### Features

* add the Packagist composer package (cresset/jibs) ([dc7e09a](https://github.com/cresset-tools/jibs/commit/dc7e09abdf36acff79dcdec6b53268829d8ebd23))

## Changelog
