// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! An audiobook and ebook server that keeps one place in both. `pbpd`
//! runs it and `pbp` manages it.

pub mod align;
pub mod api;
pub mod app;
pub mod audio;
pub mod audiobookshelf;
pub mod browse;
pub mod config;
pub mod control;
pub mod covers;
pub mod db;
pub mod details;
pub mod epub;
pub mod files;
pub mod html;
pub mod import;
pub mod lookup;
pub mod model;
pub mod organize;
pub mod pairing;
pub mod scan;
pub mod server;
pub mod systemd;
pub mod uploads;
