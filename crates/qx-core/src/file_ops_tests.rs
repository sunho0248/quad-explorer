//! Comprehensive unit and adversarial acceptance tests for PR 4 file operations
//! (docs/architecture.md §3).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use qx_win::file_ops::{
    OpenAccess, ReparseKind, ShareMode, VolumeStreamSupport, create_hard_link, create_junction,
    create_relative_file_exclusive, create_symlink, encrypt_file, enumerate_streams,
    get_reparse_point_raw, is_process_elevated, open_existing_dir_follow, open_relative_existing,
    open_relative_stream_existing, open_root_no_follow, query_attribute_tag, read_handle,
    set_custom_guid_reparse_point, set_sparse_file_size,
};
use qx_win::shell_ops::{
    NukeDialogAutoClicker, ShellDeleteEvent, ShellRecycleResult, cleanup_recycled_test_item,
    query_recycle_bin,
};
use qx_win::{LiveCounters, WideCString};

use crate::file_op_queue::{FileOpEvent, FileOpQueue, FileOpRequest};
use crate::file_ops::{
    ConflictChoice, ConflictDecision, FileOpOptions, FileOpPrompt, FileOpTestHooks,
    NonRecyclableDecision, PartialMoveReason, PromptReply, ReadOnlyDecision, SimpleCallbacks,
    SkipReason, SourceSnapshotAfter, SourceSnapshotBefore, Step4Decision, StreamManifestEntry,
    WrittenStreamManifest, alloc_op_id, classify_recycle_results,
    cleanup_unmoved_destination_copies, copy_items, create_new_folder, decide_source_delete,
    move_items, permanent_delete, recycle_bin_delete, rename_entry,
};
use crate::{TEST_COUNTER_LOCK, WidePath};

struct TempRoot {
    dir: PathBuf,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl TempRoot {
    fn create(tag: &str) -> Self {
        let lock = TEST_COUNTER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self::create_unlocked(tag, Some(lock))
    }

    fn create_child_only(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "qx-fops-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        dir
    }

    fn create_unlocked(tag: &str, lock: Option<std::sync::MutexGuard<'static, ()>>) -> Self {
        let dir = Self::create_child_only(tag);
        Self {
            dir,
            _lock: lock
                .unwrap_or_else(|| TEST_COUNTER_LOCK.lock().unwrap_or_else(|e| e.into_inner())),
        }
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        // Safely remove temp dir without following any junctions inside it.
        if let Ok(wp) = WidePath::from_os_str(self.dir.as_os_str())
            && let Ok(ext) = wp.extended_cstr()
            && let Ok(h) =
                open_root_no_follow(&ext, OpenAccess::DirHoldDelete, ShareMode::ReadWrite, false)
        {
            let _ = qx_win::file_ops::delete_owned_dir_tree_by_handle(h);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn wp(p: &Path) -> WidePath {
    WidePath::from_os_str(p.as_os_str()).unwrap()
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn ext_cstr(p: &Path) -> WideCString {
    wp(p).extended_cstr().unwrap()
}

fn write_ads(file_path: &Path, stream_name: &str, data: &[u8]) {
    // Open the named stream directly (`\\?\path:stream:$DATA`) without opening the main stream for
    // writing, matching how an external process adds a new ADS while the main stream is locked.
    let mut full = file_path.as_os_str().to_os_string();
    full.push(stream_name);
    fs::write(PathBuf::from(full), data).unwrap();
}

fn read_ads(file_path: &Path, stream_name: &str) -> Option<Vec<u8>> {
    let parent = wp(file_path.parent()?);
    let name = w(file_path.file_name()?.to_str()?);
    let ph = open_existing_dir_follow(
        &parent.extended_cstr().ok()?,
        OpenAccess::DirHold,
        ShareMode::All,
    )
    .ok()?;
    let fh =
        open_relative_existing(&ph, &name, OpenAccess::FileRead, ShareMode::All, false).ok()?;
    let sh =
        open_relative_stream_existing(&fh, &w(stream_name), OpenAccess::StreamRead, ShareMode::All)
            .ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = read_handle(&sh, &mut buf).ok()?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Some(out)
}

fn default_prompt(p: FileOpPrompt) -> PromptReply {
    match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Skip,
            apply_to_all: false,
        }),
        FileOpPrompt::ReadOnly { .. } => PromptReply::ReadOnly(ReadOnlyDecision {
            clear_readonly: false,
            apply_to_all: false,
            cancel: false,
        }),
        FileOpPrompt::NonRecyclable { .. } => {
            PromptReply::NonRecyclable(NonRecyclableDecision::SkipAll)
        }
    }
}

// =================================================================================================
// 1. Basic operations, conflicts, unbuffered I/O, and FileOpQueue
// =================================================================================================

#[test]
fn new_folder_and_rename_including_case_only_and_no_clobber() {
    let root = TempRoot::create("basic-rn");
    let created = create_new_folder(&wp(root.path()), &w("Alpha")).unwrap();
    assert!(root.path().join("Alpha").is_dir());
    assert_eq!(created, wp(&root.path().join("Alpha")));
    // Duplicate new folder must fail cleanly.
    assert!(create_new_folder(&wp(root.path()), &w("Alpha")).is_err());
    // Invalid characters rejected.
    assert!(create_new_folder(&wp(root.path()), &w(r"bad\name")).is_err());
    assert!(create_new_folder(&wp(root.path()), &w("bad:name")).is_err());

    fs::write(root.path().join("report.txt"), b"v1").unwrap();
    fs::write(root.path().join("other.txt"), b"v2").unwrap();

    // Case-only rename succeeds and preserves content.
    rename_entry(&wp(root.path()), &w("report.txt"), &w("REPORT.txt")).unwrap();
    let st = qx_win::fs::stat_entry_with_name(&ext_cstr(&root.path().join("report.txt")))
        .unwrap()
        .unwrap();
    assert_eq!(
        String::from_utf16_lossy(&st.exact_name.unwrap()),
        "REPORT.txt"
    );
    assert_eq!(fs::read(root.path().join("REPORT.txt")).unwrap(), b"v1");

    // Renaming onto a distinct existing file must fail without clobbering it.
    assert!(rename_entry(&wp(root.path()), &w("REPORT.txt"), &w("other.txt")).is_err());
    assert_eq!(fs::read(root.path().join("REPORT.txt")).unwrap(), b"v1");
    assert_eq!(fs::read(root.path().join("other.txt")).unwrap(), b"v2");
}

#[test]
fn copy_and_move_conflict_overwrite_skip_rename_and_apply_to_all() {
    let root = TempRoot::create("conflict");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    for (name, body) in [
        ("a.txt", b"new-a"),
        ("b.txt", b"new-b"),
        ("c.txt", b"new-c"),
    ] {
        fs::write(src.join(name), body).unwrap();
        fs::write(dst.join(name), format!("old-{name}")).unwrap();
    }

    // Individual choices: Overwrite a.txt, Skip b.txt, Rename c.txt.
    let prompts_seen = Arc::new(AtomicUsize::new(0));
    let ps = Arc::clone(&prompts_seen);
    let mut cb = SimpleCallbacks::new(move |p| {
        let idx = ps.fetch_add(1, Ordering::Relaxed);
        match p {
            FileOpPrompt::Conflict { .. } => {
                let choice = match idx {
                    0 => ConflictChoice::Overwrite,
                    1 => ConflictChoice::Skip,
                    _ => ConflictChoice::Rename,
                };
                PromptReply::Conflict(ConflictDecision {
                    choice,
                    apply_to_all: false,
                })
            }
            _ => default_prompt(p),
        }
    });
    let items = vec![
        (wp(&src), w("a.txt")),
        (wp(&src), w("b.txt")),
        (wp(&src), w("c.txt")),
    ];
    let rep = copy_items(
        alloc_op_id(),
        &items,
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert_eq!(prompts_seen.load(Ordering::Relaxed), 3);
    assert_eq!(rep.succeeded, 2);
    assert_eq!(rep.skipped.len(), 1);
    assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"new-a");
    assert_eq!(fs::read(dst.join("b.txt")).unwrap(), b"old-b.txt");
    assert_eq!(fs::read(dst.join("c.txt")).unwrap(), b"old-c.txt");
    assert_eq!(fs::read(dst.join("c (2).txt")).unwrap(), b"new-c");

    // Apply-to-all Rename across all 3 items must prompt ONLY ONCE.
    let prompts2 = Arc::new(AtomicUsize::new(0));
    let p2 = Arc::clone(&prompts2);
    let mut cb2 = SimpleCallbacks::new(move |_| {
        p2.fetch_add(1, Ordering::Relaxed);
        PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Rename,
            apply_to_all: true,
        })
    });
    let rep2 = copy_items(
        alloc_op_id(),
        &items,
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb2,
        0,
    );
    assert_eq!(prompts2.load(Ordering::Relaxed), 1);
    assert_eq!(rep2.succeeded, 3);
    assert_eq!(fs::read(dst.join("a (2).txt")).unwrap(), b"new-a");
    assert_eq!(fs::read(dst.join("b (2).txt")).unwrap(), b"new-b");
    assert_eq!(fs::read(dst.join("c (3).txt")).unwrap(), b"new-c");

    // Copying a folder into its own descendant must be refused cleanly.
    let nested = src.join("sub");
    fs::create_dir(&nested).unwrap();
    let mut cb3 = SimpleCallbacks::new(default_prompt);
    let self_rep = copy_items(
        alloc_op_id(),
        &[(wp(root.path()), w("src"))],
        &wp(&nested),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb3,
        0,
    );
    assert_eq!(self_rep.succeeded, 0);
    assert_eq!(self_rep.skipped.len(), 1);
    assert_eq!(self_rep.skipped[0].reason, SkipReason::CannotMoveIntoSelf);
}

#[test]
fn unbuffered_io_copy_and_move_non_sector_aligned_byte_identical() {
    let root = TempRoot::create("unbuf-op");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    // 4096 * 5 + 317 bytes (non-sector-aligned) with unbuffered threshold lowered to 4096.
    let payload: Vec<u8> = (0..(4096 * 5 + 317))
        .map(|i| ((i * 73) % 251) as u8)
        .collect();
    fs::write(src.join("large.bin"), &payload).unwrap();
    write_ads(&src.join("large.bin"), ":meta:$DATA", b"sidecar-tag");

    let opts = FileOpOptions {
        unbuffered_threshold_bytes: 4096,
        force_cross_volume: true,
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("large.bin"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert!(
        rep.failed.is_empty() && rep.partial_moves.is_empty(),
        "{rep:?}"
    );
    assert_eq!(rep.succeeded, 1);
    assert!(!src.join("large.bin").exists());
    assert_eq!(fs::read(dst.join("large.bin")).unwrap(), payload);
    assert_eq!(
        read_ads(&dst.join("large.bin"), ":meta:$DATA").unwrap(),
        b"sidecar-tag"
    );
}

#[test]
fn file_op_queue_runs_fifo_prompts_and_returns_counters_to_baseline() {
    let root = TempRoot::create("queue");
    let before = LiveCounters::snapshot();
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("x.txt"), b"fresh").unwrap();
    fs::write(dst.join("x.txt"), b"stale").unwrap();

    {
        let wakes = Arc::new(AtomicUsize::new(0));
        let w_c = Arc::clone(&wakes);
        let mut q = FileOpQueue::new(move || {
            w_c.fetch_add(1, Ordering::Relaxed);
        });
        let (op_id, _cancel) = q.submit(
            FileOpRequest::Copy {
                items: vec![(wp(&src), w("x.txt"))],
                dst_dir: wp(&dst),
            },
            FileOpOptions::default(),
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut done = None;
        while std::time::Instant::now() < deadline {
            while let Some(ev) = q.try_recv() {
                match ev {
                    FileOpEvent::Prompt(p) => {
                        p.reply(PromptReply::Conflict(ConflictDecision {
                            choice: ConflictChoice::Overwrite,
                            apply_to_all: false,
                        }));
                    }
                    FileOpEvent::Completed(rep) => {
                        done = Some(rep);
                    }
                    _ => {}
                }
            }
            if done.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let rep = done.expect("queue op did not finish");
        assert_eq!(rep.op_id, op_id);
        assert_eq!(rep.succeeded, 1);
        assert_eq!(fs::read(dst.join("x.txt")).unwrap(), b"fresh");
        assert!(wakes.load(Ordering::Relaxed) > 0);
    }

    assert_eq!(LiveCounters::snapshot(), before);
}

// =================================================================================================
// 2. Links, unknown name-surrogate reparse tags, and swapped parents (§3 lines 403–417)
// =================================================================================================

#[test]
fn junction_permanent_delete_and_copy_never_traverse_outside_target() {
    let root = TempRoot::create("junction");
    let outside = root.path().join("outside");
    let tree = root.path().join("tree");
    let copy_dst = root.path().join("copy_dst");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&tree).unwrap();
    fs::create_dir(&copy_dst).unwrap();

    fs::write(outside.join("secret.bin"), b"MUST_STAY_BYTE_IDENTICAL").unwrap();
    fs::write(tree.join("local.txt"), b"inside").unwrap();
    create_junction(
        &ext_cstr(&tree.join("link_out")),
        &w(&outside.to_string_lossy()),
    )
    .unwrap();

    // Copy of `tree` into `copy_dst` must recreate a junction, NOT copy `secret.bin` into a folder!
    let mut cb = SimpleCallbacks::new(default_prompt);
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        &wp(&copy_dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(copy_rep.failed.is_empty(), "{copy_rep:?}");
    let copied_link = copy_dst.join("tree").join("link_out");
    let copied_h = open_root_no_follow(
        &ext_cstr(&copied_link),
        OpenAccess::ReparseRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    let tag = query_attribute_tag(&copied_h).unwrap();
    assert_eq!(tag.reparse_kind(), ReparseKind::MountPoint);
    // Reparse buffer matches original junction target.
    let orig_h = open_root_no_follow(
        &ext_cstr(&tree.join("link_out")),
        OpenAccess::ReparseRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    assert_eq!(
        get_reparse_point_raw(&copied_h).unwrap(),
        get_reparse_point_raw(&orig_h).unwrap()
    );
    drop(copied_h);
    drop(orig_h);

    // Permanent delete of `tree` must remove `tree` + its junction and leave `outside` byte-identical!
    let del_rep = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(del_rep.failed.is_empty(), "{del_rep:?}");
    assert!(!tree.exists());
    assert!(outside.is_dir());
    assert_eq!(
        fs::read(outside.join("secret.bin")).unwrap(),
        b"MUST_STAY_BYTE_IDENTICAL"
    );
}

#[test]
fn symlink_copy_and_delete_never_follow_target() {
    let root = TempRoot::create("symlink");
    let outside = root.path().join("outside");
    let tree = root.path().join("tree");
    let dst = root.path().join("dst");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&tree).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(outside.join("target.txt"), b"TARGET_BYTES").unwrap();

    let link_path = tree.join("sym_out");
    if create_symlink(
        &ext_cstr(&link_path),
        &WideCString::new(&outside.to_string_lossy()).unwrap(),
        true,
    )
    .is_err()
    {
        // Symlink creation requires Developer Mode or elevation; skip gracefully if unavailable.
        return;
    }

    let mut cb = SimpleCallbacks::new(default_prompt);
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(copy_rep.failed.is_empty(), "{copy_rep:?}");
    let copied_sym = dst.join("tree").join("sym_out");
    let h = open_root_no_follow(
        &ext_cstr(&copied_sym),
        OpenAccess::ReparseRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    assert_eq!(
        query_attribute_tag(&h).unwrap().reparse_kind(),
        ReparseKind::Symlink
    );
    drop(h);

    let del_rep = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(del_rep.failed.is_empty(), "{del_rep:?}");
    assert!(!tree.exists());
    assert_eq!(
        fs::read(outside.join("target.txt")).unwrap(),
        b"TARGET_BYTES"
    );
}

#[test]
fn unknown_name_surrogate_reparse_tag_never_traversed_on_copy_or_delete() {
    let root = TempRoot::create("unknown-tag");
    let tree = root.path().join("tree");
    let dst = root.path().join("dst");
    fs::create_dir(&tree).unwrap();
    fs::create_dir(&dst).unwrap();

    // Non-Microsoft custom reparse tag with bit 29 (IsReparseTagNameSurrogate) set.
    const CUSTOM_SURROGATE_TAG: u32 = 0x2000_9999;
    let custom_dir = tree.join("opaque_surrogate");
    fs::create_dir(&custom_dir).unwrap();
    let h = open_root_no_follow(
        &ext_cstr(&custom_dir),
        OpenAccess::ReparseWriteDelete,
        ShareMode::All,
        false,
    )
    .unwrap();
    let guid: [u8; 16] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        0x01,
    ];
    if let Err(err) = set_custom_guid_reparse_point(&h, CUSTOM_SURROGATE_TAG, guid, b"opaque") {
        if !is_process_elevated() {
            // §3 line 408: locally skipped when not elevated; CI runners are elevated.
            return;
        }
        panic!("FSCTL_SET_REPARSE_POINT failed while elevated: {err}");
    }
    assert_eq!(
        query_attribute_tag(&h).unwrap().reparse_kind(),
        ReparseKind::UnknownSurrogate(CUSTOM_SURROGATE_TAG)
    );
    drop(h);

    // Copy must NOT traverse it and must skip & report it as UnknownNameSurrogate.
    let mut cb = SimpleCallbacks::new(default_prompt);
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(
        copy_rep
            .skipped
            .iter()
            .any(|s| s.reason == SkipReason::UnknownNameSurrogate(CUSTOM_SURROGATE_TAG)),
        "{copy_rep:?}"
    );
    assert!(!dst.join("tree").join("opaque_surrogate").exists());

    // Delete must remove the link itself without trying to enumerate inside it.
    let del_rep = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree"))],
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(del_rep.failed.is_empty(), "{del_rep:?}");
    assert!(!tree.exists());
}

#[test]
fn parent_swapped_after_verification_blocked_and_swapped_child_skipped() {
    let root = TempRoot::create("swap");
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("protected.txt"), b"DO_NOT_TOUCH").unwrap();

    // Part 1: Hook pauses right after subfolder `sub` is opened and verified. Attempting to rename
    // `sub` away and replace it with a junction MUST fail with a sharing violation because `sub`
    // is held open without `FILE_SHARE_DELETE`.
    let tree1 = root.path().join("tree1");
    let sub1 = tree1.join("sub");
    fs::create_dir_all(&sub1).unwrap();
    fs::write(sub1.join("inner.txt"), b"bye").unwrap();

    let rename_failed_as_expected = Arc::new(AtomicBool::new(false));
    let rf_c = Arc::clone(&rename_failed_as_expected);
    let sub1_c = sub1.clone();
    let moved_away = root.path().join("moved_away");
    let outside_c = outside.clone();

    let opts1 = FileOpOptions {
        hooks: FileOpTestHooks {
            after_dir_verified: Some(Arc::new(move |path_u16| {
                let p = String::from_utf16_lossy(path_u16);
                if p.ends_with(r"\tree1\sub") {
                    let res = fs::rename(&sub1_c, &moved_away);
                    if res.is_err() {
                        rf_c.store(true, Ordering::Release);
                    } else {
                        let _ =
                            create_junction(&ext_cstr(&sub1_c), &w(&outside_c.to_string_lossy()));
                    }
                }
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let del1 = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree1"))],
        Arc::new(AtomicBool::new(false)),
        &opts1,
        &mut cb,
        0,
    );
    assert!(
        rename_failed_as_expected.load(Ordering::Acquire),
        "held ancestor directory must reject rename with sharing violation"
    );
    assert!(del1.failed.is_empty(), "{del1:?}");
    assert!(!tree1.exists());
    assert_eq!(
        fs::read(outside.join("protected.txt")).unwrap(),
        b"DO_NOT_TOUCH"
    );

    // Part 2: Even if a swap happens BEFORE the child subfolder is opened (between listing the
    // parent and opening `sub`), relative `NtCreateFile(FILE_OPEN_REPARSE_POINT)` + tag/FileId
    // verification detects the swap, NEVER reaches the junction's target, and reports it skipped!
    let tree2 = root.path().join("tree2");
    let sub2 = tree2.join("sub");
    fs::create_dir_all(&sub2).unwrap();
    fs::write(sub2.join("inner.txt"), b"x").unwrap();

    let swapped_once = Arc::new(AtomicBool::new(false));
    let sw_c = Arc::clone(&swapped_once);
    let sub2_c = sub2.clone();
    let parked = root.path().join("parked_sub2");
    let outside_c2 = outside.clone();

    let opts2 = FileOpOptions {
        hooks: FileOpTestHooks {
            before_child_open: Some(Arc::new(move |path_u16| {
                let p = String::from_utf16_lossy(path_u16);
                if p.ends_with(r"\tree2\sub") && !sw_c.swap(true, Ordering::AcqRel) {
                    fs::rename(&sub2_c, &parked).unwrap();
                    create_junction(&ext_cstr(&sub2_c), &w(&outside_c2.to_string_lossy())).unwrap();
                }
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let del2 = permanent_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("tree2"))],
        Arc::new(AtomicBool::new(false)),
        &opts2,
        &mut cb,
        0,
    );
    assert!(swapped_once.load(Ordering::Acquire));
    assert!(
        del2.skipped
            .iter()
            .any(|s| s.reason == SkipReason::ParentSwappedOrIdChanged),
        "{del2:?}"
    );
    assert_eq!(
        fs::read(outside.join("protected.txt")).unwrap(),
        b"DO_NOT_TOUCH",
        "outside target must stay byte-identical!"
    );
}

// =================================================================================================
// 3. Writing destination: hard links, EFS, and temp cleanup on cancel (§3 lines 443–450)
// =================================================================================================

#[test]
fn hard_link_overwrite_preserves_outside_link_byte_for_byte() {
    let root = TempRoot::create("hardlink");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    let outside = root.path().join("outside");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::create_dir(&outside).unwrap();

    fs::write(src.join("doc.bin"), b"NEW_OVERWRITE_CONTENT_12345").unwrap();
    fs::write(dst.join("doc.bin"), b"OLD_HARDLINKED_DATA").unwrap();
    create_hard_link(
        &ext_cstr(&outside.join("linked_copy.bin")),
        &ext_cstr(&dst.join("doc.bin")),
    )
    .unwrap();

    let mut cb = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Overwrite,
            apply_to_all: false,
        }),
        _ => default_prompt(p),
    });
    let rep = copy_items(
        alloc_op_id(),
        &[(wp(&src), w("doc.bin"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert!(rep.failed.is_empty(), "{rep:?}");
    assert_eq!(rep.succeeded, 1);
    assert_eq!(
        fs::read(dst.join("doc.bin")).unwrap(),
        b"NEW_OVERWRITE_CONTENT_12345"
    );
    assert_eq!(
        fs::read(outside.join("linked_copy.bin")).unwrap(),
        b"OLD_HARDLINKED_DATA",
        "outside hard link must retain old bytes verbatim!"
    );
}

#[test]
fn efs_encrypted_file_is_skipped_without_creating_dest_or_temp() {
    let root = TempRoot::create("efs");
    let src = root.path().join("src");
    let dst_copy = root.path().join("dst_copy");
    let dst_move = root.path().join("dst_move");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst_copy).unwrap();
    fs::create_dir(&dst_move).unwrap();

    const MARKER: &[u8] = b"QX_EFS_SECRET_PLAINTEXT_MARKER_987654321";
    let efs_file = src.join("secret.txt");
    fs::write(&efs_file, MARKER).unwrap();
    if encrypt_file(&ext_cstr(&efs_file)).is_err() {
        // EFS is unavailable on Windows Home; runs on Windows Server CI runners (§3 line 449).
        return;
    }

    let mut cb = SimpleCallbacks::new(default_prompt);
    let copy_rep = copy_items(
        alloc_op_id(),
        &[(wp(&src), w("secret.txt"))],
        &wp(&dst_copy),
        Arc::new(AtomicBool::new(false)),
        &FileOpOptions::default(),
        &mut cb,
        0,
    );
    assert_eq!(copy_rep.succeeded, 0);
    assert_eq!(copy_rep.skipped.len(), 1);
    assert_eq!(copy_rep.skipped[0].reason, SkipReason::EncryptedEfs);
    assert_eq!(fs::read_dir(&dst_copy).unwrap().count(), 0);

    let move_opts = FileOpOptions {
        force_cross_volume: true,
        ..Default::default()
    };
    let move_rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("secret.txt"))],
        &wp(&dst_move),
        Arc::new(AtomicBool::new(false)),
        &move_opts,
        &mut cb,
        0,
    );
    assert_eq!(move_rep.succeeded, 0);
    assert_eq!(move_rep.skipped.len(), 1);
    assert_eq!(move_rep.skipped[0].reason, SkipReason::EncryptedEfs);
    assert_eq!(fs::read_dir(&dst_move).unwrap().count(), 0);
    assert!(efs_file.exists(), "EFS source must remain intact");
}

#[test]
fn cancel_during_copy_deletes_temp_file_leaving_clean_destination() {
    let root = TempRoot::create("cancel-copy");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("big.dat"), vec![0xABu8; 1024 * 1024]).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let c_hook = Arc::clone(&cancel);
    let opts = FileOpOptions {
        hooks: FileOpTestHooks {
            during_copy_stream: Some(Arc::new(move |_| {
                c_hook.store(true, Ordering::Release);
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = copy_items(
        alloc_op_id(),
        &[(wp(&src), w("big.dat"))],
        &wp(&dst),
        cancel,
        &opts,
        &mut cb,
        0,
    );
    assert!(rep.cancelled);
    assert_eq!(rep.succeeded, 0);
    assert_eq!(
        fs::read_dir(&dst).unwrap().count(),
        0,
        "temp file must be deleted through its handle on cancel"
    );
}

// =================================================================================================
// 4. Cross-volume Move & Step 4 adversarial tests (§3 lines 493–514)
// =================================================================================================

#[test]
fn step4_decision_unit_test_all_injected_metadata_cases() {
    let main_entry = |sz: u64| StreamManifestEntry::new(&w("::$DATA"), sz);
    let ads_entry = |name: &str, sz: u64| StreamManifestEntry::new(&w(name), sz);

    let before_ntfs = SourceSnapshotBefore {
        main_size: 100,
        change_time: 5000,
        last_write_time: 4000,
        volume_streams: VolumeStreamSupport::Supported,
    };
    let manifest =
        WrittenStreamManifest::new(100, vec![main_entry(100), ads_entry(":z:$DATA", 12)]);
    let matching_after = SourceSnapshotAfter {
        main_size: 100,
        change_time: 5000,
        last_write_time: 4000,
        streams: Some(vec![ads_entry(":Z:$DATA", 12), main_entry(100)]),
    };

    // Happy path (case-insensitive stream name match, exact ChangeTime & size).
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &matching_after),
        Step4Decision::DeleteSource
    );

    // 1. Changed main size -> keep source.
    let mut changed_size = matching_after.clone();
    changed_size.main_size = 101;
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &changed_size),
        Step4Decision::KeepSource(PartialMoveReason::SizeChanged)
    );

    // 2. Changed ChangeTime -> keep source.
    let mut changed_ct = matching_after.clone();
    changed_ct.change_time = 5001;
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &changed_ct),
        Step4Decision::KeepSource(PartialMoveReason::ChangeTimeChanged)
    );

    // 3. Missing ChangeTime (0) on NTFS -> keep source.
    let mut zero_ct = matching_after.clone();
    zero_ct.change_time = 0;
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &zero_ct),
        Step4Decision::KeepSource(PartialMoveReason::ChangeTimeUnavailable)
    );

    // 4. Changed stream list (added stream not in written manifest) -> keep source.
    let mut added_stream = matching_after.clone();
    added_stream.streams = Some(vec![
        main_entry(100),
        ads_entry(":z:$DATA", 12),
        ads_entry(":sneaky:$DATA", 4),
    ]);
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &added_stream),
        Step4Decision::KeepSource(PartialMoveReason::StreamSetChanged)
    );

    // 5. Stream resized vs written manifest -> keep source.
    let mut resized_stream = matching_after.clone();
    resized_stream.streams = Some(vec![main_entry(100), ads_entry(":z:$DATA", 13)]);
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &resized_stream),
        Step4Decision::KeepSource(PartialMoveReason::StreamSetChanged)
    );

    // 6. Stream list unreadable (`None`) -> keep source.
    let mut unreadable_streams = matching_after.clone();
    unreadable_streams.streams = None;
    assert_eq!(
        decide_source_delete(&before_ntfs, &manifest, &unreadable_streams),
        Step4Decision::KeepSource(PartialMoveReason::StreamListUnavailable)
    );

    // 7. Unknown volume stream support -> keep source.
    let before_unknown = SourceSnapshotBefore {
        volume_streams: VolumeStreamSupport::Unknown,
        ..before_ntfs
    };
    assert_eq!(
        decide_source_delete(&before_unknown, &manifest, &matching_after),
        Step4Decision::KeepSource(PartialMoveReason::StreamListUnavailable)
    );

    // 8. FAT without streams: changed last_write_time or missing last_write_time -> keep source;
    //    unchanged size + nonzero last_write_time -> delete source (§3 line 479).
    let before_fat = SourceSnapshotBefore {
        main_size: 100,
        change_time: 0,
        last_write_time: 4000,
        volume_streams: VolumeStreamSupport::Unsupported,
    };
    let manifest_fat = WrittenStreamManifest::new(100, vec![main_entry(100)]);
    let fat_changed_mtime = SourceSnapshotAfter {
        main_size: 100,
        change_time: 0,
        last_write_time: 4002,
        streams: None,
    };
    assert_eq!(
        decide_source_delete(&before_fat, &manifest_fat, &fat_changed_mtime),
        Step4Decision::KeepSource(PartialMoveReason::LastWriteTimeChanged)
    );
    let fat_zero_mtime = SourceSnapshotAfter {
        last_write_time: 0,
        ..fat_changed_mtime
    };
    assert_eq!(
        decide_source_delete(&before_fat, &manifest_fat, &fat_zero_mtime),
        Step4Decision::KeepSource(PartialMoveReason::LastWriteTimeChanged)
    );
    let fat_ok = SourceSnapshotAfter {
        main_size: 100,
        change_time: 0,
        last_write_time: 4000,
        streams: None,
    };
    assert_eq!(
        decide_source_delete(&before_fat, &manifest_fat, &fat_ok),
        Step4Decision::DeleteSource
    );
}

#[test]
fn cross_volume_move_cancel_mid_tree_and_cleanup_only_created_copies() {
    let root = TempRoot::create("xvol-cancel");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    let src_tree = src.join("tree");
    fs::create_dir_all(&src_tree).unwrap();
    fs::create_dir_all(&dst).unwrap();

    // Pre-existing file in dst must NEVER be removed by post-cancel cleanup!
    fs::write(dst.join("preexisting.txt"), b"KEEP_ME").unwrap();

    for i in 0..6 {
        fs::write(src_tree.join(format!("f{i}.txt")), format!("payload-{i}")).unwrap();
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let moved_seen = Arc::new(AtomicUsize::new(0));
    let c_hook = Arc::clone(&cancel);
    let ms_hook = Arc::clone(&moved_seen);

    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            // Cancel right as the 3rd file is about to be deleted from source (after 2 files moved).
            after_verify_before_delete: Some(Arc::new(move |_| {
                if ms_hook.fetch_add(1, Ordering::Relaxed) >= 2 {
                    c_hook.store(true, Ordering::Release);
                }
            })),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("tree"))],
        &wp(&dst),
        cancel,
        &opts,
        &mut cb,
        0,
    );
    assert!(rep.cancelled);
    assert_eq!(rep.succeeded, 2);

    // Every file is either: moved (only at dst, byte-identical), unmoved (intact at src, maybe
    // copied at dst on the 3rd file where cancel hit right before source delete).
    let mut moved_only_dst = 0usize;
    let mut intact_at_src = 0usize;
    for i in 0..6 {
        let name = format!("f{i}.txt");
        let expected = format!("payload-{i}").into_bytes();
        let at_src = src_tree.join(&name);
        let at_dst = dst.join("tree").join(&name);
        if at_src.exists() {
            assert_eq!(fs::read(&at_src).unwrap(), expected);
            intact_at_src += 1;
        } else {
            assert_eq!(fs::read(&at_dst).unwrap(), expected);
            moved_only_dst += 1;
        }
    }
    assert_eq!(moved_only_dst, 2);
    assert_eq!(intact_at_src, 4);

    // Clean up ONLY unmoved destination copies created by this op: preexisting.txt and moved files stay!
    let (removed, _failed) = cleanup_unmoved_destination_copies(&rep.unmoved_created_copies);
    assert!(
        removed >= 1,
        "expected unmoved 3rd file's dest copy to be cleaned"
    );
    assert_eq!(fs::read(dst.join("preexisting.txt")).unwrap(), b"KEEP_ME");
}

#[test]
fn cross_volume_move_modify_after_verify_blocked_by_share_mode() {
    let root = TempRoot::create("mod-after-verify");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    let src_file = src.join("data.txt");
    fs::write(&src_file, b"ORIGINAL_DATA").unwrap();

    let append_blocked = Arc::new(AtomicBool::new(false));
    let ab_c = Arc::clone(&append_blocked);
    let sf_c = src_file.clone();

    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            after_verify_before_delete: Some(Arc::new(move |_| {
                let res = fs::OpenOptions::new().append(true).open(&sf_c);
                assert!(
                    res.is_err(),
                    "appending to locked move source must fail with sharing violation"
                );
                ab_c.store(true, Ordering::Release);
            })),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("data.txt"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert!(append_blocked.load(Ordering::Acquire));
    assert!(
        rep.failed.is_empty() && rep.partial_moves.is_empty(),
        "{rep:?}"
    );
    assert_eq!(rep.succeeded, 1);
    assert!(!src_file.exists());
    assert_eq!(fs::read(dst.join("data.txt")).unwrap(), b"ORIGINAL_DATA");
}

#[test]
fn cross_volume_move_source_or_ads_held_open_for_writing_stays_at_source() {
    let root = TempRoot::create("open-write");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();

    // Case A: Main stream held open for writing before move starts.
    let f_main = src.join("busy_main.txt");
    fs::write(&f_main, b"v1").unwrap();
    let mut writer = fs::OpenOptions::new().append(true).open(&f_main).unwrap();
    use std::io::Write;
    writer.write_all(b"-newest").unwrap();
    writer.flush().unwrap();

    // Case B: Main data unchanged, but a named ADS is held open for writing!
    let f_ads = src.join("busy_ads.txt");
    fs::write(&f_ads, b"main-stable").unwrap();
    write_ads(&f_ads, ":meta:$DATA", b"ads-v1");
    let parent_h =
        open_existing_dir_follow(&ext_cstr(&src), OpenAccess::DirHold, ShareMode::All).unwrap();
    let f_ads_h = open_relative_existing(
        &parent_h,
        &w("busy_ads.txt"),
        OpenAccess::FileRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    let ads_writer = open_relative_stream_existing(
        &f_ads_h,
        &w(":meta:$DATA"),
        OpenAccess::StreamWrite,
        ShareMode::All,
    )
    .unwrap();

    let opts = FileOpOptions {
        force_cross_volume: true,
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[
            (wp(&src), w("busy_main.txt")),
            (wp(&src), w("busy_ads.txt")),
        ],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );

    drop(writer);
    drop(ads_writer);
    drop(f_ads_h);
    drop(parent_h);

    assert_eq!(rep.succeeded, 0);
    assert_eq!(rep.skipped.len(), 2);
    assert!(
        rep.skipped
            .iter()
            .all(|s| s.reason == SkipReason::SourceBusy)
    );
    assert!(!dst.join("busy_main.txt").exists());
    assert!(!dst.join("busy_ads.txt").exists());
    assert_eq!(fs::read(&f_main).unwrap(), b"v1-newest");
    assert_eq!(fs::read(&f_ads).unwrap(), b"main-stable");
    assert_eq!(read_ads(&f_ads, ":meta:$DATA").unwrap(), b"ads-v1");
}

#[test]
fn cross_volume_move_stream_added_during_and_after_copy_keeps_source_and_reports_partial() {
    let root = TempRoot::create("stream-added");
    let src = root.path().join("src");
    let dst1 = root.path().join("dst1");
    let dst2 = root.path().join("dst2");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst1).unwrap();
    fs::create_dir(&dst2).unwrap();

    // Run 1: New named stream created on source DURING copying -> caught by manifest comparison!
    let f1 = src.join("during.txt");
    fs::write(&f1, b"MAIN_1").unwrap();
    let f1_c = f1.clone();
    let opts1 = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            during_copy_stream: Some(Arc::new(move |_| {
                write_ads(&f1_c, ":added_during:$DATA", b"NEW_STREAM_1");
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep1 = move_items(
        alloc_op_id(),
        &[(wp(&src), w("during.txt"))],
        &wp(&dst1),
        Arc::new(AtomicBool::new(false)),
        &opts1,
        &mut cb,
        0,
    );
    assert_eq!(rep1.succeeded, 0);
    assert_eq!(rep1.partial_moves.len(), 1, "{rep1:?}");
    assert!(f1.exists(), "source must be kept");
    assert_eq!(fs::read(&f1).unwrap(), b"MAIN_1");
    assert_eq!(
        read_ads(&f1, ":added_during:$DATA").unwrap(),
        b"NEW_STREAM_1"
    );
    assert_eq!(fs::read(dst1.join("during.txt")).unwrap(), b"MAIN_1");

    // Run 2: New named stream created on source AFTER verification -> caught before delete mark!
    let f2 = src.join("after.txt");
    fs::write(&f2, b"MAIN_2").unwrap();
    let f2_c = f2.clone();
    let opts2 = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            after_verify_before_delete: Some(Arc::new(move |_| {
                write_ads(&f2_c, ":added_after:$DATA", b"NEW_STREAM_2");
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let rep2 = move_items(
        alloc_op_id(),
        &[(wp(&src), w("after.txt"))],
        &wp(&dst2),
        Arc::new(AtomicBool::new(false)),
        &opts2,
        &mut cb,
        0,
    );
    assert_eq!(rep2.succeeded, 0);
    assert_eq!(rep2.partial_moves.len(), 1, "{rep2:?}");
    assert!(f2.exists(), "source must be kept");
    assert_eq!(fs::read(&f2).unwrap(), b"MAIN_2");
    assert_eq!(
        read_ads(&f2, ":added_after:$DATA").unwrap(),
        b"NEW_STREAM_2"
    );
    assert_eq!(fs::read(dst2.join("after.txt")).unwrap(), b"MAIN_2");
}

#[test]
fn cross_volume_move_new_file_appearing_in_source_dir_keeps_folder_and_reports_partial() {
    let root = TempRoot::create("nonempty-src");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    let folder = src.join("dir");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(folder.join("first.txt"), b"one").unwrap();

    let folder_c = folder.clone();
    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks: FileOpTestHooks {
            after_verify_before_delete: Some(Arc::new(move |_| {
                let _ = fs::write(folder_c.join("appeared_late.txt"), b"late");
            })),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let rep = move_items(
        alloc_op_id(),
        &[(wp(&src), w("dir"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
    assert!(
        rep.partial_moves
            .iter()
            .any(|p| p.reason == PartialMoveReason::NonEmptySourceDir),
        "{rep:?}"
    );
    assert!(folder.exists(), "non-empty source folder must be kept");
    assert_eq!(fs::read(folder.join("appeared_late.txt")).unwrap(), b"late");
    assert_eq!(fs::read(dst.join("dir").join("first.txt")).unwrap(), b"one");
}

/// Helper test invoked as a child subprocess by `cross_volume_move_process_kill_interruption_never_loses_files`.
#[test]
fn interruption_child_worker() {
    let Ok(step) = std::env::var("QX_INTERRUPT_STEP") else {
        return; // normal test run: no-op
    };
    let src = PathBuf::from(std::env::var("QX_INTERRUPT_SRC").unwrap());
    let dst = PathBuf::from(std::env::var("QX_INTERRUPT_DST").unwrap());
    let ready = PathBuf::from(std::env::var("QX_INTERRUPT_READY").unwrap());

    let signal_and_park = move || {
        fs::write(&ready, b"READY").unwrap();
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    };

    let mut hooks = FileOpTestHooks::default();
    match step.as_str() {
        "during_copy" => hooks.during_copy_stream = Some(Arc::new(move |_| signal_and_park())),
        "after_verify_before_rename" => {
            hooks.after_verify_before_rename = Some(Arc::new(move |_| signal_and_park()))
        }
        "after_rename_before_delete" => {
            hooks.after_verify_before_delete = Some(Arc::new(move |_| signal_and_park()))
        }
        "after_delete_mark_before_recheck" => {
            hooks.after_delete_mark_before_recheck = Some(Arc::new(move |_| signal_and_park()))
        }
        other => panic!("unknown step: {other}"),
    }

    let opts = FileOpOptions {
        force_cross_volume: true,
        hooks,
        ..Default::default()
    };
    let mut cb = SimpleCallbacks::new(default_prompt);
    let _ = move_items(
        alloc_op_id(),
        &[(wp(&src), w("victim.bin"))],
        &wp(&dst),
        Arc::new(AtomicBool::new(false)),
        &opts,
        &mut cb,
        0,
    );
}

#[test]
fn cross_volume_move_process_kill_interruption_never_loses_files() {
    let exe = std::env::current_exe().unwrap();
    let main_payload = b"INTERRUPTION_TEST_PAYLOAD_0123456789_ABCDEF".to_vec();
    let ads_payload = b"ZONE_IDENTIFIER_METADATA".to_vec();

    for step in [
        "during_copy",
        "after_verify_before_rename",
        "after_rename_before_delete",
        "after_delete_mark_before_recheck",
    ] {
        let root = TempRoot::create(&format!("kill-{step}"));
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        let ready = root.path().join("ready.flag");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();

        let src_file = src.join("victim.bin");
        fs::write(&src_file, &main_payload).unwrap();
        write_ads(&src_file, ":zone:$DATA", &ads_payload);

        let mut child = std::process::Command::new(&exe)
            .args([
                "--exact",
                "file_ops_tests::interruption_child_worker",
                "--nocapture",
            ])
            .env("QX_INTERRUPT_STEP", step)
            .env("QX_INTERRUPT_SRC", &src)
            .env("QX_INTERRUPT_DST", &dst)
            .env("QX_INTERRUPT_READY", &ready)
            .spawn()
            .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready.exists() && std::time::Instant::now() < deadline {
            if let Some(st) = child.try_wait().unwrap() {
                panic!("child exited early at step {step}: {st}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ready.exists(), "child never reached step {step}");

        // Abrupt OS TerminateProcess!
        child.kill().unwrap();
        let _ = child.wait();

        // Invariant (§3): for every source item, the source is intact OR the destination has a
        // verified complete copy (including all streams)!
        let dst_file = dst.join("victim.bin");
        let src_intact = src_file.exists()
            && fs::read(&src_file).ok().as_deref() == Some(main_payload.as_slice())
            && read_ads(&src_file, ":zone:$DATA").as_deref() == Some(ads_payload.as_slice());
        let dst_complete = dst_file.exists()
            && fs::read(&dst_file).ok().as_deref() == Some(main_payload.as_slice())
            && read_ads(&dst_file, ":zone:$DATA").as_deref() == Some(ads_payload.as_slice());

        assert!(
            src_intact || dst_complete,
            "DATA LOSS at step {step}: src_intact={src_intact}, dst_complete={dst_complete}"
        );
        // Earlier steps before rename must leave source strictly intact.
        if matches!(step, "during_copy" | "after_verify_before_rename") {
            assert!(src_intact, "source must stay intact when killed at {step}");
        }
        // Steps after rename must already have a complete destination copy.
        if matches!(
            step,
            "after_rename_before_delete" | "after_delete_mark_before_recheck"
        ) {
            assert!(dst_complete, "dest must be complete when killed at {step}");
        }
    }
}

// =================================================================================================
// 5. Recycle Bin accounting: unit test + real IFileOperation integration test (§3.2)
// =================================================================================================

#[test]
fn recycle_bin_accounting_unit_test_every_combination() {
    let raw = ShellRecycleResult {
        events: vec![
            ShellDeleteEvent {
                item_path: Some(w(r"C:\tmp\a.txt")),
                hr: 0,
                newly_created_present: true,
                newly_created_path: Some(w(r"C:\$Recycle.Bin\S-1\$R1.txt")),
            },
            ShellDeleteEvent {
                item_path: Some(w(r"C:\tmp\b.txt")),
                hr: 0,
                newly_created_present: true,
                newly_created_path: Some(w(r"C:\$Recycle.Bin\S-1\$R2.txt")),
            },
            // Succeeded with NULL `psiNewlyCreated` -> permanently deleted by shell (NOT restorable).
            ShellDeleteEvent {
                item_path: Some(w(r"C:\tmp\nuked.bin")),
                hr: 0,
                newly_created_present: false,
                newly_created_path: None,
            },
            // Failed HRESULT.
            ShellDeleteEvent {
                item_path: Some(w(r"C:\tmp\locked.txt")),
                hr: -2147024891, // E_ACCESSDENIED
                newly_created_present: false,
                newly_created_path: None,
            },
        ],
        parse_failures: vec![(w(r"C:\tmp\bad"), 2)],
        aborted: true,
        overall_hr: -2144927744,
    };

    // Shell batch had 9 items: 2 recycled, 1 nuked, 1 failed, 1 parse failure => 4 not reached.
    // Pre-check had 3 skipped, 1 permanently deleted, 0 failed.
    let acc = classify_recycle_results(9, 3, 1, 0, &raw);
    assert_eq!(acc.recycled, 2);
    assert_eq!(acc.deleted_permanently, 2); // 1 shell nuke + 1 pre-check permanent
    assert_eq!(acc.skipped, 3);
    assert_eq!(acc.failed, 2); // 1 PostDeleteItem err + 1 parse failure
    assert_eq!(acc.not_reached, 4);
    assert!(acc.aborted);

    let summary = acc.format_summary();
    assert_eq!(
        summary,
        "Cancelled. Recycle Bin: 2 (can be restored). Deleted permanently: 2. Skipped: 3. Failed: 2. Not touched: 4."
    );
}

#[test]
fn recycle_bin_integration_mixed_batch_accounting_and_nuke_warning() {
    let root = TempRoot::create("recycle-int");
    let drive_root = wp(root.path()).drive_root_cstr().unwrap();

    // Ensure the test drive has Recycle Bin enabled before running the real shell integration check.
    let Ok(rb_before) = query_recycle_bin(&drive_root) else {
        return;
    };
    if !qx_win::shell_ops::can_volume_recycle(&drive_root) {
        return;
    }

    // Create batch files:
    // - `rec1.txt`, `rec2.txt`: normal recyclable files -> Recycle Bin (psiNewlyCreated != NULL).
    // - `no_rb_perm.txt`: simulated Recycle-Bin-off volume -> deleted permanently by pre-check choice.
    // - `no_rb_skip.txt`: simulated Recycle-Bin-off volume -> skipped in pre-check dialog.
    // - `too_big_nuke.bin`: sparse file exceeding Recycle Bin capacity -> triggers real Shell nuke
    //   warning dialog, answered "Yes" by `NukeDialogAutoClicker` -> `psiNewlyCreated == NULL`.
    let rec1 = root.path().join("rec1.txt");
    let rec2 = root.path().join("rec2.txt");
    let no_rb_perm = root.path().join("no_rb_perm.txt");
    let no_rb_skip = root.path().join("no_rb_skip.txt");
    let too_big = root.path().join("too_big_nuke.bin");

    fs::write(&rec1, b"recycle-one").unwrap();
    fs::write(&rec2, b"recycle-two").unwrap();
    fs::write(&no_rb_perm, b"perm-precheck").unwrap();
    fs::write(&no_rb_skip, b"skip-precheck").unwrap();

    // Create sparse file with huge logical size (2 TiB logical, 0 bytes on disk) so Windows Shell
    // always exceeds Recycle Bin MaxCapacity and triggers its real nuke warning!
    let mut created_sparse = false;
    if let Ok(dir_h) = open_existing_dir_follow(
        &ext_cstr(root.path()),
        OpenAccess::DirCreateWrite,
        ShareMode::ReadWrite,
    ) && let Ok(fh) = create_relative_file_exclusive(
        &dir_h,
        &w("too_big_nuke.bin"),
        OpenAccess::FileReadWriteDelete,
        ShareMode::All,
        false,
    ) && set_sparse_file_size(&fh, 2 * 1024 * 1024 * 1024 * 1024).is_ok()
    {
        created_sparse = true;
    }

    // Batch 1: rec1 + rec2 + no_rb_perm (DeletePermanently) + too_big (shell nuke via auto-clicker).
    let no_rb_perm_wp = wp(&no_rb_perm);
    let opts_perm = FileOpOptions {
        hooks: FileOpTestHooks {
            can_recycle_override: Some(Arc::new(move |p| p != &no_rb_perm_wp)),
            ..Default::default()
        },
        ..Default::default()
    };

    let mut batch1 = vec![
        (wp(root.path()), w("rec1.txt")),
        (wp(root.path()), w("rec2.txt")),
        (wp(root.path()), w("no_rb_perm.txt")),
    ];
    if created_sparse {
        batch1.push((wp(root.path()), w("too_big_nuke.bin")));
    }

    let clicker = if created_sparse {
        Some(NukeDialogAutoClicker::start().unwrap())
    } else {
        None
    };

    let mut cb_perm = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::NonRecyclable { .. } => {
            PromptReply::NonRecyclable(NonRecyclableDecision::DeletePermanently)
        }
        _ => default_prompt(p),
    });
    let rep1 = recycle_bin_delete(
        alloc_op_id(),
        &batch1,
        Arc::new(AtomicBool::new(false)),
        &opts_perm,
        &mut cb_perm,
        0,
    );
    let nuke_dialog_seen = clicker.as_ref().is_some_and(|c| c.clicked_dialog());
    drop(clicker);

    // Batch 2: no_rb_skip (simulated Recycle-Bin-off volume, user chooses SkipAll).
    let no_rb_skip_wp = wp(&no_rb_skip);
    let opts_skip = FileOpOptions {
        hooks: FileOpTestHooks {
            can_recycle_override: Some(Arc::new(move |p| p != &no_rb_skip_wp)),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut cb_skip = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::NonRecyclable { .. } => {
            PromptReply::NonRecyclable(NonRecyclableDecision::SkipAll)
        }
        _ => default_prompt(p),
    });
    let rep2 = recycle_bin_delete(
        alloc_op_id(),
        &[(wp(root.path()), w("no_rb_skip.txt"))],
        Arc::new(AtomicBool::new(false)),
        &opts_skip,
        &mut cb_skip,
        0,
    );

    let acc1 = rep1.recycle.as_ref().unwrap();
    let acc2 = rep2.recycle.as_ref().unwrap();

    // Verify Recycle Bin item count increased by `acc1.recycled` BEFORE cleaning up our recycled items.
    let rb_after = query_recycle_bin(&drive_root).unwrap();
    let recycled_paths = acc1.recycled_paths.clone();

    // Always clean up ONLY our test's recycled items in `$Recycle.Bin` before assertions so even
    // a failed assertion never leaves test files in the user's Recycle Bin!
    for rp in &recycled_paths {
        cleanup_recycled_test_item(rp);
    }

    assert_eq!(acc1.recycled, 2, "expected 2 recycled items: {acc1:?}");
    assert_eq!(
        acc1.recycled_paths.len() as u64,
        acc1.recycled,
        "every recycled item must have non-NULL psiNewlyCreated"
    );
    assert_eq!(
        rb_after.num_items.saturating_sub(rb_before.num_items),
        acc1.recycled,
        "SHQueryRecycleBinW item delta must equal restorable recycled count (before={}, after={})",
        rb_before.num_items,
        rb_after.num_items
    );

    let expected_perm = if created_sparse && !too_big.exists() {
        2 // 1 pre-check permanent + 1 shell nuke
    } else {
        1
    };
    assert_eq!(
        acc1.deleted_permanently, expected_perm,
        "permanently deleted count mismatch: {acc1:?}"
    );
    assert!(!rec1.exists() && !rec2.exists());
    assert!(!no_rb_perm.exists());
    if created_sparse {
        assert!(
            nuke_dialog_seen,
            "expected real Windows Shell nuke warning dialog"
        );
        assert!(!too_big.exists(), "shell-nuked sparse file must be gone");
    }

    assert_eq!(acc2.skipped, 1);
    assert_eq!(acc2.recycled, 0);
    assert_eq!(acc2.deleted_permanently, 0);
    assert!(no_rb_skip.exists(), "skipped file must stay intact!");
}

// =================================================================================================
// 6. Zero handle / resource growth after many operations
// =================================================================================================

#[test]
fn repeated_file_ops_return_debug_counters_and_os_handles_to_baseline() {
    let root = TempRoot::create("churn-ops");
    let a = root.path().join("a");
    let b = root.path().join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();

    // Warm up once, then snapshot both debug counters and OS kernel handle count.
    let before = LiveCounters::snapshot();
    let os_handles_before = qx_win::metrics::current_process_handle_count().unwrap();

    let mut cb = SimpleCallbacks::new(|p| match p {
        FileOpPrompt::Conflict { .. } => PromptReply::Conflict(ConflictDecision {
            choice: ConflictChoice::Overwrite,
            apply_to_all: true,
        }),
        _ => default_prompt(p),
    });

    for i in 0..40 {
        let name = format!("item_{i}.txt");
        let renamed = format!("item_{i}_ren.txt");
        let folder = format!("dir_{i}");
        fs::write(a.join(&name), format!("content-{i}")).unwrap();
        write_ads(&a.join(&name), ":tag:$DATA", b"meta");

        // Copy with ADS.
        let r1 = copy_items(
            alloc_op_id(),
            &[(wp(&a), w(&name))],
            &wp(&b),
            Arc::new(AtomicBool::new(false)),
            &FileOpOptions::default(),
            &mut cb,
            0,
        );
        assert_eq!(r1.succeeded, 1);

        // Cross-volume move.
        let r2 = move_items(
            alloc_op_id(),
            &[(wp(&a), w(&name))],
            &wp(&b),
            Arc::new(AtomicBool::new(false)),
            &FileOpOptions {
                force_cross_volume: true,
                ..Default::default()
            },
            &mut cb,
            0,
        );
        assert_eq!(r2.succeeded, 1);

        // Rename & new folder.
        rename_entry(&wp(&b), &w(&name), &w(&renamed)).unwrap();
        create_new_folder(&wp(&b), &w(&folder)).unwrap();

        // Permanent delete both.
        let r3 = permanent_delete(
            alloc_op_id(),
            &[(wp(&b), w(&renamed)), (wp(&b), w(&folder))],
            Arc::new(AtomicBool::new(false)),
            &FileOpOptions::default(),
            &mut cb,
            0,
        );
        assert_eq!(r3.succeeded, 2);
    }

    let after = LiveCounters::snapshot();
    assert_eq!(
        after, before,
        "debug RAII counters leaked across 40 op cycles"
    );
    let os_handles_after = qx_win::metrics::current_process_handle_count().unwrap();
    assert!(
        os_handles_after <= os_handles_before + 2,
        "OS handles grew: {os_handles_before} -> {os_handles_after}"
    );

    // Ensure enumerate_streams works cleanly on a multi-stream file too.
    let probe = a.join("probe.txt");
    fs::write(&probe, b"abc").unwrap();
    write_ads(&probe, ":s1:$DATA", b"12345");
    let ph = open_existing_dir_follow(&ext_cstr(&a), OpenAccess::DirHold, ShareMode::All).unwrap();
    let fh = open_relative_existing(
        &ph,
        &w("probe.txt"),
        OpenAccess::FileRead,
        ShareMode::All,
        false,
    )
    .unwrap();
    let streams = enumerate_streams(&fh).unwrap();
    assert!(streams.len() >= 2);
    drop(fh);
    drop(ph);
    assert_eq!(LiveCounters::snapshot(), before);
}
