// SPDX-License-Identifier: CECILL-C
// Copyright (C) 2026 Jonathan Mills
// Translated from Robinhood's list manager, src/list_mgr/
// (Copyright (C) CEA/DAM, CeCILL-C).
//
// This software is governed by the CeCILL-C license under French law and
// abiding by the rules of distribution of free software (see LICENSE).

//! Lamplighter's list manager in Rust (stage 2b of doc/RUST-PLAN.md): the
//! database layer the read-only tools need, translated from the C list
//! manager. It talks to MariaDB through libmariadb, the client library
//! and calls the C code uses ([`mysql`]), so connections, queries and
//! error messages are the same.

pub mod attrset;
pub mod filter;
pub mod fsinfo;
pub mod get;
pub mod init;
pub mod lmgr;
#[cfg(feature = "lustre")]
pub mod lustre;
pub mod matching;
pub mod mysql;
pub mod report;
pub mod remove;
pub mod schema;
pub mod tags;
pub mod write;

/// The list manager's result codes (DB_* in list_mgr.h).
pub mod rc {
    pub const DB_SUCCESS: i32 = 0;
    pub const DB_NOT_EXISTS: i32 = 2;
    pub const DB_ALREADY_EXISTS: i32 = 3;
    pub const DB_END_OF_LIST: i32 = 4;
    pub const DB_OUT_OF_DATE: i32 = 5;
    pub const DB_CONNECT_FAILED: i32 = 6;
    pub const DB_REQUEST_FAILED: i32 = 7;
    pub const DB_BUFFER_TOO_SMALL: i32 = 8;
    pub const DB_NO_MEMORY: i32 = 9;
    pub const DB_ATTR_MISSING: i32 = 10;
    pub const DB_NOT_SUPPORTED: i32 = 11;
    pub const DB_INVALID_ARG: i32 = 12;
    pub const DB_READ_ONLY_ATTR: i32 = 13;
    pub const DB_NOT_ALLOWED: i32 = 14;
    pub const DB_TRG_NOT_EXISTS: i32 = 15;
    pub const DB_DEADLOCK: i32 = 16;
    pub const DB_BAD_SCHEMA: i32 = 17;
    pub const DB_NEED_ALTER: i32 = 18;
    pub const DB_RBH_SIG_SHUTDOWN: i32 = 19;
}

/// HAVE_CHANGELOGS: a build with Lustre changelogs
pub const CHANGELOGS: bool = cfg!(feature = "changelogs");

/// _LUSTRE: a Lustre build
pub const LUSTRE: bool = cfg!(feature = "lustre");

/// lustre_project_get_id (Lustre builds; 0 elsewhere, never called)
pub fn project_get_id(log: &lamplighter_config::logs::LogState, path: &[u8]) -> i32 {
    #[cfg(feature = "lustre")]
    return lustre::project_get_id(log, path);
    #[cfg(not(feature = "lustre"))]
    {
        let _ = (log, path);
        0
    }
}

/// LISTMGR_TAG
pub const LISTMGR_TAG: &str = "ListMgr";
