// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Tyrian, the raster editor of Hadal, built on hadal's app crate (hadal ADR-062).
//!
//! An image file opens as the bottom layer of a document. The document's state is how large its
//! canvas is, its layers and groups, where they are, their masks, the strokes painted on them and what is selected ([`Layers`]), which the `tyrian.*` commands and `brush.stroke` edit. Pixels come from the raster port, out of process
//! ([`RasterEngine`]); files are read and written by Hadal ([`Images`]).

mod commands;
mod engine;
mod export;
mod kept;
mod layers;
mod merging;
mod moving;
mod painting;
mod panel;
mod placing;
mod selecting;
mod thumbnails;

pub use commands::{blend_label, blend_modes};
pub use engine::{EngineLaunch, RasterEngine};
pub use layers::{BACKGROUND, Entry, Layers, Row};
pub use painting::Strokes;

use abyss_hadal_app::{App, Choices, Commands, ExportType, Images, Painter, PortEngine, Selects, Shown};
use std::path::Path;
use std::sync::Arc;

/// The app's id, and the prefix and set name of its commands.
pub const ID: &str = "tyrian";

/// The extension of a saved Tyrian document.
const DOCUMENT_TYPE: &str = "tyr";

/// The image types Hadal reads ([`Images::file_types`]).
const FILE_TYPES: &[&str] = &["png", "jpg", "jpeg", "tif", "tiff", "webp"];

pub struct Tyrian {
    images: Arc<dyn Images>,
    engine: Option<RasterEngine>,
}

impl Tyrian {
    /// The raster engine starts with the first document, as `launch` says. `images` reads and
    /// writes the files, and can be the one the shell has.
    pub fn new(launch: EngineLaunch, images: Arc<dyn Images>) -> Tyrian {
        debug_assert_eq!(images.file_types(), FILE_TYPES);
        Tyrian { engine: Some(RasterEngine::new(launch, images.clone())), images }
    }
}

impl App for Tyrian {
    type Doc = Layers;

    fn id(&self) -> &'static str {
        ID
    }

    fn title(&self) -> Option<&'static str> {
        Some("Tyrian")
    }

    /// `docs/commands/tyrian.md` lists them.
    fn commands_version(&self) -> u32 {
        8
    }

    fn commands(&self, r: &mut Commands<Layers>) {
        commands::register(r, &self.images);
    }

    fn file_types(&self) -> &'static [&'static str] {
        FILE_TYPES
    }

    fn document_type(&self) -> Option<&'static str> {
        Some(DOCUMENT_TYPE)
    }

    fn exports(&self) -> &'static [ExportType] {
        export::EXPORTS
    }

    fn new_doc(&self, source: &Path) -> Layers {
        Layers::of_image(source)
    }

    fn show(&self, doc: &Layers) -> Shown {
        panel::show(doc)
    }

    fn choices(&self, doc: &Layers, source: &str) -> Choices {
        commands::choices(doc, source)
    }

    fn crop(&self) -> Option<&'static str> {
        Some(commands::CROP)
    }

    fn place(&self) -> Option<&'static str> {
        Some(commands::PLACE)
    }

    fn selects(&self) -> Option<Selects> {
        Some(selecting::SELECTS)
    }

    fn painter(&self) -> Option<&dyn Painter<Layers>> {
        Some(self)
    }

    fn engines(&mut self) -> Vec<Box<dyn PortEngine<Layers>>> {
        self.engine.take().map(|e| Box::new(e) as Box<dyn PortEngine<Layers>>).into_iter().collect()
    }
}
