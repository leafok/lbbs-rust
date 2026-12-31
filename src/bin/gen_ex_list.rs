/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `gen_ex_list` — `php utils/bin/gen_ex_list.php` as a binary: one digest menu file per board
//! whose `ex_menu_update` flag is set, written under `var/gen_ex/`.
use std::process::ExitCode;

use lbbs::{batch, gen_ex_list};

fn main() -> ExitCode {
    batch::run(&batch::SPEC_GEN_EX_LIST, gen_ex_list::run)
}
