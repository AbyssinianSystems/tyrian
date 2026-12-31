// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! `hadal-app-tyrian`: Tyrian as a program of its own (hadal ADR-062). Hadal starts it.

use abyss_hadal_app::{link, program};
use abyss_hadal_tyrian::{EngineLaunch, Tyrian};

/// Copied byte for byte: the adapter reports this file's hash.
const ADAPTER: &[u8] = include_bytes!("../adapter/raster.toml");

fn main() -> std::process::ExitCode {
    // hadal's CI sets the commit for a build that is shipped.
    let commit = option_env!("TYRIAN_COMMIT").filter(|c| !c.is_empty()).unwrap_or("dev");
    let (version, os, arch) = (env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
    let build = format!("hadal-app-tyrian {version} (commit {commit}, {os} {arch})");
    program::main("Tyrian", version, &build, |images| {
        let adapter = program::adapter_manifest("tyrian-adapter-raster.toml", ADAPTER);
        link(Tyrian::new(adapter.map_or_else(EngineLaunch::Off, EngineLaunch::Manifest), images))
    })
}
