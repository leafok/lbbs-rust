/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `gen_section_menu_phpbb` — `php utils/bin/gen_section_menu_phpbb.php` as a binary:
//! `conf/menu.conf` plus the phpBB categories and forums reported by the connector
//! worker, written as `var/menu_merged.conf` and the empty TOP10 placeholders.

use std::process::ExitCode;

use lbbs::{batch, daemon, gen_section_menu_phpbb};

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let program = argv.first().cloned().unwrap_or_default();
    let args = &argv[1..];
    let root = match daemon::enter_server_root(&program) {
        Ok(root) => root,
        Err(error) => {
            print!("{error}");
            return ExitCode::from(batch::EXIT_FATAL as u8);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            print!("{error}");
            return ExitCode::from(batch::EXIT_FATAL as u8);
        }
    };
    runtime.block_on(async move {
        match gen_section_menu_phpbb::run(args, &root).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(failure) => {
                print!("{}", failure.message);
                ExitCode::from(failure.code as u8)
            }
        }
    })
}
