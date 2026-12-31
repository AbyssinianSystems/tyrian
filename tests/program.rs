// SPDX-FileCopyrightText: 2026 Abyssinian Systems
// SPDX-License-Identifier: GPL-3.0-or-later

//! Tyrian as the program that Hadal starts, checked from outside with hadal's own suite.

use abyss_hadal_adapter_image::ImageEngine;
use abyss_hadal_app::{Invocation, Value};
use abyss_hadal_app_conformance::Subject;
use abyss_hadal_port_image::ImagePort;
use abyss_hadal_port_image_host::ImageHost;
use port_harness::adapter::Handler;
use port_harness::conformance::AdapterBinary;
use port_harness::supervisor::Launch;
use std::path::PathBuf;
use std::sync::Arc;

static ADAPTER: AdapterBinary =
    AdapterBinary::new("tyrian-adapter-raster", "tyrian-adapter-raster", "TYRIAN_ADAPTER_RASTER_BIN", env!("CARGO_MANIFEST_DIR"));

fn text(v: &str) -> Value {
    Value::Text(v.into())
}

#[test]
fn hadal_can_run_it() {
    let program = PathBuf::from(env!("CARGO_BIN_EXE_hadal-app-tyrian"));
    // The program looks for it in its own folder.
    assert_eq!(ADAPTER.path().unwrap().parent(), program.parent());

    let dir = tempfile::tempdir().unwrap();
    let document = dir.path().join("in.png");
    // More than one tile each way.
    let (w, h) = (300, 270);
    let mut file = png::Encoder::new(std::fs::File::create(&document).unwrap(), w, h);
    file.set_color(png::ColorType::Rgba);
    let pixels: Vec<u8> = (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, (x ^ y) as u8, 255])).collect();
    file.write_header().unwrap().write_image_data(&pixels).unwrap();

    // Hadal's side of image files, with its engine in this process.
    let engine = || Box::new(ImageEngine::new(false, None)) as Box<dyn Handler<ImagePort>>;
    let images = Arc::new(ImageHost::new(move || Ok(Launch::InProcess(Arc::new(engine)))));
    let edits = vec![
        Invocation::new("tyrian.add_fill_layer").arg("color", text("#3080C080")),
        Invocation::new("tyrian.add_layer"),
        Invocation::new("tyrian.place_image").arg("path", text(document.to_str().unwrap())).arg("above", Value::Int(1)),
        Invocation::new("tyrian.add_fill_layer").arg("color", text("#C0302040")),
    ];
    Subject { program, document, edits, images: Some(images) }.check();
}
