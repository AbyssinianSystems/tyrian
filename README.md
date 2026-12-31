# Tyrian

Tyrian is the raster editor of [Hadal](https://github.com/AbyssinianSystems/hadal), a suite of native creative apps. It is meant to replace Photoshop and Fresco.

## Status

Pre-alpha. Tyrian opens PNG, JPEG, TIFF and WebP files as layers, starts blank canvases, places more pictures as layers, edits and paints on the layers, and exports PNG, JPEG, TIFF and WebP. It is a program that Hadal starts and shows in its window.

- Commands: [`docs/commands/tyrian.md`](docs/commands/tyrian.md)
- Engine spike: [`docs/engine-spike.md`](docs/engine-spike.md)

## Working on it

`cargo build` makes the program `hadal-app-tyrian` and its engine `tyrian-adapter-raster`. `cargo test` runs everything: most tests with the engines in process, and `tests/program.rs` with both programs, as Hadal starts them.

To use a build of your own in Hadal, set `HADAL_APP_DIR` to the folder that holds the two programs.

To try a change in hadal along with one here, point Cargo at your checkout with a `[patch."https://github.com/AbyssinianSystems/hadal"]` table in a file outside the repository: `cargo --config FILE test`.

## Licence

Code is GPL-3.0-or-later ([`COPYING`](COPYING)). Docs are CC-BY-SA-4.0. Files carry SPDX information per [REUSE](https://reuse.software/).
