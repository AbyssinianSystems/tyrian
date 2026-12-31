// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! `tyrian-adapter-raster`: hadal's raster engine, as the program that Tyrian starts with
//! `--socket NAME --parent PID`. It has a name of its own because Tyrian can pin another hadal than the one
//! it is installed with, and each has to find the adapter it was built with.

use abyss_hadal_adapter_raster::RasterEngine;
use abyss_hadal_port_raster::{RasterPort, Reply, Request};
use port_harness::adapter::{Handler, RequestCtx, adapter_main_checked};
use port_harness::{Hello, PortError, fnv1a64};
use std::process::ExitCode;

const NAME: &str = env!("CARGO_PKG_NAME");
const MANIFEST: &[u8] = include_bytes!("../raster.toml");

struct Engine(RasterEngine);

impl Handler<RasterPort> for Engine {
    fn hello(&self) -> Hello {
        Hello { adapter: NAME.into(), manifest_id: "tyrian.adapter.raster".into(), manifest_hash: fnv1a64(MANIFEST), ..self.0.hello() }
    }

    fn handle(&self, req: Request, ctx: &RequestCtx<'_, RasterPort>) -> Result<Reply, PortError> {
        self.0.handle(req, ctx)
    }
}

fn build() -> String {
    let commit = option_env!("TYRIAN_COMMIT").filter(|c| !c.is_empty()).unwrap_or("dev");
    format!("{NAME} {} (commit {commit}, {} {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH)
}

fn main() -> ExitCode {
    if std::env::args().skip(1).eq(["--version"]) {
        println!("{}", build());
        return ExitCode::SUCCESS;
    }
    // It is sandboxed and writes no files. Tyrian passes on what it says on stderr.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        eprintln!(
            "{}
{}",
            build(),
            std::backtrace::Backtrace::force_capture()
        );
    }));
    adapter_main_checked::<RasterPort, _>(|args| {
        if !args.extra.is_empty() {
            return Err(format!("unknown arguments {:?}", args.extra));
        }
        RasterEngine::from_args(args).map(Engine)
    })
}
