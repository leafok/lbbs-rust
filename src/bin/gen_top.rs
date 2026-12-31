/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `gen_top` — `php utils/bin/gen_top.php` as a binary: the ten hottest articles of the
//! recommended boards, as `var/bbs_top.txt` and `var/bbs_top_menu.conf`.
use std::process::ExitCode;

use lbbs::{batch, gen_top};

fn main() -> ExitCode {
    batch::run(&batch::SPEC_GEN_TOP, gen_top::run)
}
