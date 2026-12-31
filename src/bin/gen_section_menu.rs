/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `gen_section_menu` — `php utils/bin/gen_section_menu.php` as a binary: `conf/menu.conf` plus
//! the board and digest menus read from the database, as `var/menu_merged.conf`.
use std::process::ExitCode;

use lbbs::{batch, gen_section_menu};

fn main() -> ExitCode {
    batch::run(&batch::SPEC_GEN_SECTION_MENU, gen_section_menu::run)
}
