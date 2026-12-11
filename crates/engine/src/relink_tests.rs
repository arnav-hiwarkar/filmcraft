//! Offline media and relinking end to end: moved media opens offline (the slate renders),
//! relinking one file finds the others by folder remap, fingerprint mismatches are refused,
//! Make Offline, folder search and undo.

use filmcraft_media::DemoScene;
use filmcraft_project::ItemId;
use filmcraft_render::offline::{OfflineReason, slate_rgba8};
use filmcraft_time::FrameRate;
use serde_json::json;

use crate::Session;
use crate::media_test_util::{frame_rgba, make_movie, make_movie_at, psnr, session_with, tmp_dir};
use crate::relink::{apply_remap, derive_remap};

const W: u32 = 160;
const H: u32 = 90;

/// A saved project at `<root>/Project/p.fcproj` using `<root>/Media/{a,b}.mov`.
fn saved_project(root: &std::path::Path) -> (String, Vec<ItemId>) {
    let media = root.join("Media");
    std::fs::create_dir_all(&media).unwrap();
    let (a, b) = (media.join("a.mov"), media.join("b.mov"));
    make_movie(&a, DemoScene::Aurora, W, H, 12);
    make_movie(&b, DemoScene::CityNight, W, H, 12);
    let (mut s, items, _) = session_with(&[&a, &b]);
    let proj = root.join("Project");
    std::fs::create_dir_all(&proj).unwrap();
    let path = proj.join("p.fcproj").to_string_lossy().into_owned();
    s.execute("file.save", json!({"path": path})).unwrap();
    (path, items)
}

fn open(path: &str) -> Session {
    let mut s = Session::default();
    s.execute("file.open", json!({"path": path})).unwrap();
    s
}

#[test]
fn identity_and_remap_helpers() {
    let a = crate::relink::identity_of_bytes(&vec![7u8; 3 << 20]);
    let mut v = vec![7u8; 3 << 20];
    v[(3 << 20) - 5] = 1;
    let b = crate::relink::identity_of_bytes(&v);
    assert_eq!(a.size, b.size);
    assert_ne!(a.fingerprint, b.fingerprint, "a change in the last MiB changes the fingerprint");
    assert_eq!(derive_remap("/Volumes/A/shoot/day1/a.mov", "/Users/me/shoot/day1/a.mov"), Some(("/Volumes/A".into(), "/Users/me".into())));
    assert_eq!(derive_remap(r"D:\proj\media\a.mov", "/Volumes/D/proj/media/a.mov"), Some(("D:".into(), "/Volumes/D".into())));
    assert_eq!(apply_remap(r"D:\proj\media\b.mov", "D:", "/Volumes/D").as_deref(), Some("/Volumes/D/proj/media/b.mov"));
    assert_eq!(apply_remap("/Volumes/AB/x.mov", "/Volumes/A", "/x"), None, "prefix must end at a separator");
}

#[test]
fn moved_media_opens_offline_and_relinks_others_by_folder() {
    let root = tmp_dir("relink-moved");
    let (path, items) = saved_project(&root);
    let online = frame_rgba(&mut open(&path), 3, 1.0).2;
    // move the media folder
    let moved = root.join("Moved").join("Media");
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    std::fs::rename(root.join("Media"), &moved).unwrap();

    let mut s = Session::default();
    let r = s.execute("file.open", json!({"path": path})).unwrap();
    assert_eq!(r["missingMedia"], json!(2), "{r}");
    assert!(s.offline.prompt, "the Link Media dialog is requested");
    let (w, h, px) = frame_rgba(&mut s, 3, 1.0);
    let slate = slate_rgba8(w, h, "a.mov", OfflineReason::Missing);
    assert!(psnr(&px, &slate) > 40.0, "offline clip renders the offline slate");
    let m = s.execute("media.findMissing", json!({})).unwrap();
    assert_eq!(m["missing"].as_array().unwrap().len(), 2);

    // link a; b follows by the derived folder remap
    let r = s.execute("media.relink", json!({"item": items[0].0, "path": moved.join("a.mov").to_string_lossy()})).unwrap();
    assert_eq!(r["relinked"].as_array().unwrap().len(), 2, "{r}");
    assert_eq!(r["remaining"], json!([]));
    assert!(!s.offline.prompt);
    assert_eq!(frame_rgba(&mut s, 3, 1.0).2, online, "relinked media renders as before the move");
    let b_path = s.project.item(items[1]).unwrap().as_media().unwrap().media.clone();
    let filmcraft_project::MediaRef::File { path: b_path } = b_path else { panic!("relinked media must remain file-based") };
    assert_eq!(std::path::Path::new(&b_path), moved.join("b.mov"));
    // undo brings the old (missing) paths back, and the slate with them
    s.execute("edit.undo", json!({})).unwrap();
    assert!(psnr(&frame_rgba(&mut s, 3, 1.0).2, &slate) > 40.0);
    s.execute("edit.redo", json!({})).unwrap();
    assert_eq!(frame_rgba(&mut s, 3, 1.0).2, online);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn auto_relink_by_prefix_and_by_folder_search() {
    let root = tmp_dir("relink-auto");
    let (path, items) = saved_project(&root);
    let dest = root.join("Archive").join("2026");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::rename(root.join("Media"), dest.join("Media")).unwrap();
    let mut s = open(&path);
    let r = s.execute("media.autoRelink", json!({"from": root.join("Media").to_string_lossy(), "to": dest.join("Media").to_string_lossy()})).unwrap();
    assert_eq!(r["relinked"].as_array().unwrap().len(), 2, "{r}");
    assert!(s.execute("media.findMissing", json!({})).unwrap()["missing"].as_array().unwrap().is_empty());

    // again, this time searching a folder tree
    let mut s = open(&path);
    let r = s.execute("media.search", json!({"folder": root.to_string_lossy(), "item": items[1].0})).unwrap();
    let c = &r["results"][0]["candidates"][0];
    assert_eq!(c["identityMatch"], json!(true), "{r}");
    let r = s.execute("media.autoRelink", json!({"folder": root.to_string_lossy()})).unwrap();
    assert_eq!(r["relinked"].as_array().unwrap().len(), 2, "{r}");
    let _ = std::fs::remove_dir_all(&root);
}

// An EDL line with no `* SOURCE FILE:` names its file by clip name only. Imported away from the
// file, the clip is missing like any file that isn't found: the folder search and Relink Others
// find it, and opening the project asks for it. It was made offline, which all three skip.
#[test]
fn edl_clips_named_only_by_clip_name_are_missing_not_made_offline() {
    let root = tmp_dir("relink-edl-reel");
    let media = root.join("Media");
    std::fs::create_dir_all(&media).unwrap();
    make_movie(&media.join("a.mov"), DemoScene::Aurora, W, H, 24);
    make_movie(&media.join("b.mov"), DemoScene::CityNight, W, H, 24);
    let edit = root.join("Edit");
    std::fs::create_dir_all(&edit).unwrap();
    let edl = "TITLE: CUT\nFCM: NON-DROP FRAME\n\n\
        001  A        V     C        00:00:00:00 00:00:00:12 01:00:00:00 01:00:00:12\n* FROM CLIP NAME: a.mov\n\n\
        002  B        V     C        00:00:00:00 00:00:00:12 01:00:00:12 01:00:01:00\n* FROM CLIP NAME: b.mov\n";
    std::fs::write(edit.join("cut.edl"), edl).unwrap();
    let mut s = Session::default();
    s.execute("file.import", json!({"paths": [edit.join("cut.edl").to_string_lossy()]})).unwrap();
    let m = s.execute("media.findMissing", json!({})).unwrap();
    let statuses: Vec<&str> = m["missing"].as_array().unwrap().iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["missing", "missing"], "{m}");
    let path = root.join("p.fcproj").to_string_lossy().into_owned();
    s.execute("file.saveAs", json!({"path": path})).unwrap();
    assert!(open(&path).offline.prompt, "opening the project asks for the missing files");

    // The EDL gives neither a duration nor a picture size, so those checks are off.
    let checks = json!({"duration": false, "metadata": false});
    let r = s.execute("media.autoRelink", json!({"folder": media.to_string_lossy(), "match": checks})).unwrap();
    assert_eq!(r["relinked"].as_array().unwrap().len(), 2, "{r}");
    let mut s = open(&path);
    let (item, name) = (m["missing"][0]["item"].as_u64().unwrap(), m["missing"][0]["fileName"].as_str().unwrap());
    let r = s.execute("media.relink", json!({"item": item, "path": media.join(name).to_string_lossy(), "match": checks})).unwrap();
    assert_eq!(r["remaining"], json!([]), "relinking one finds the other in its folder: {r}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fingerprint_mismatch_is_refused_unless_forced() {
    let root = tmp_dir("relink-mismatch");
    let (path, items) = saved_project(&root);
    std::fs::remove_dir_all(root.join("Media")).unwrap();
    // same name, duration, size and rate — different pictures
    let other = root.join("Other");
    std::fs::create_dir_all(&other).unwrap();
    make_movie(&other.join("a.mov"), DemoScene::Dunes, W, H, 12);
    let mut s = open(&path);
    let e = s.execute("media.relink", json!({"item": items[0].0, "path": other.join("a.mov").to_string_lossy()})).unwrap_err().to_string();
    assert!(e.contains("not the same file"), "{e}");
    assert_eq!(s.offline.missing.len(), 2, "nothing changed");
    let r =
        s.execute("media.relink", json!({"item": items[0].0, "path": other.join("a.mov").to_string_lossy(), "force": true, "relinkOthers": false})).unwrap();
    assert_eq!(r["relinked"].as_array().unwrap().len(), 1);
    assert_eq!(r["remaining"], json!([items[1].0]));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn script_marks_follow_same_file_relink_but_block_unverified_forced_replacement() {
    let root = tmp_dir("relink-script-marks");
    let (path, items) = saved_project(&root);
    let mut s = open(&path);
    let script = s.execute("script.importText", json!({"name":"Script","text":"a line"})).unwrap()["item"].as_u64().unwrap();
    let line = s.project.item(ItemId(script)).unwrap().as_script().unwrap().lines[0].id.0;
    let take = s.execute("script.addTake", json!({"item":script,"source":items[0].0,"startLine":line,"endLine":line})).unwrap()["take"].as_u64().unwrap();
    s.execute("script.addMark", json!({"item":script,"take":take,"line":line,"sourceTime":0})).unwrap();
    s.execute("file.save", json!({"path":path})).unwrap();

    let moved = root.join("Moved");
    std::fs::rename(root.join("Media"), &moved).unwrap();
    let mut s = open(&path);
    let same = moved.join("a.mov").to_string_lossy().into_owned();
    s.execute("media.relink", json!({"item":items[0].0,"path":same,"relinkOthers":false})).unwrap();
    let script_take =
        |session: &Session| session.project.item(ItemId(script)).unwrap().as_script().unwrap().take(filmcraft_project::ScriptTakeId(take)).unwrap().clone();
    assert_eq!(script_take(&s).marks[0].source_time.0, 0);
    assert_eq!(script_take(&s).source_identity, s.project.item(items[0]).unwrap().as_media().unwrap().identity);

    let other = root.join("Other");
    std::fs::create_dir_all(&other).unwrap();
    make_movie(&other.join("a.mov"), DemoScene::Dunes, W, H, 12);
    let replacement = other.join("a.mov").to_string_lossy().into_owned();
    let err = s.execute("media.relink", json!({"item":items[0].0,"path":replacement,"force":true,"relinkOthers":false})).unwrap_err().to_string();
    assert!(err.contains(crate::relink::SCRIPT_MARKS_RELINK_REVIEW), "{err}");
    assert_eq!(script_take(&s).marks.len(), 1);
    assert_eq!(s.project.item(items[0]).unwrap().as_media().unwrap().media, filmcraft_project::MediaRef::File { path: same });

    // The command accepts a user's explicit same-footage assertion. The engine cannot infer
    // visual equivalence from bytes; the UI requires a separate review before sending it.
    s.execute("media.relink", json!({"item":items[0].0,"path":replacement,"force":true,"confirmScriptSameFootage":true,"relinkOthers":false})).unwrap();
    assert_eq!(script_take(&s).marks.len(), 1);
    assert_eq!(script_take(&s).source_identity, s.project.item(items[0]).unwrap().as_media().unwrap().identity);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn confirming_one_script_relink_does_not_confirm_automatically_found_sources() {
    let root = tmp_dir("relink-script-review-each-source");
    let (path, items) = saved_project(&root);
    let mut s = open(&path);
    let script = s.execute("script.importText", json!({"name":"Script","text":"A\nB"})).unwrap()["item"].as_u64().unwrap();
    let lines: Vec<u64> = s.project.item(ItemId(script)).unwrap().as_script().unwrap().lines.iter().map(|line| line.id.0).collect();
    let takes: Vec<u64> = items
        .iter()
        .zip(&lines)
        .map(|(source, line)| {
            let take = s.execute("script.addTake", json!({"item":script,"source":source.0,"startLine":line,"endLine":line})).unwrap()["take"].as_u64().unwrap();
            s.execute("script.addMark", json!({"item":script,"take":take,"line":line,"sourceTime":0})).unwrap();
            take
        })
        .collect();
    {
        let project = std::sync::Arc::make_mut(&mut s.project);
        let doc = project.item_mut(ItemId(script)).unwrap().as_script_mut().unwrap();
        for take in &takes {
            doc.take_mut(filmcraft_project::ScriptTakeId(*take)).unwrap().source_identity = None;
        }
        // An older project can have no stored identity for an automatically matched clip.
        project.item_mut(items[1]).unwrap().as_media_mut().unwrap().identity = None;
    }
    s.execute("file.save", json!({"path":path})).unwrap();
    drop(s);

    let moved = root.join("Moved");
    std::fs::rename(root.join("Media"), &moved).unwrap();
    let mut s = open(&path);
    let result = s
        .execute(
            "media.relink",
            json!({
                "item":items[0].0,
                "path":moved.join("a.mov").to_string_lossy(),
                "relinkOthers":true,
                "confirmScriptSameFootage":true
            }),
        )
        .unwrap();
    assert_eq!(result["relinked"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["remaining"], json!([items[1].0]));
    assert_eq!(result["needsReview"][0]["item"], items[1].0);
    let second = s.project.item(ItemId(script)).unwrap().as_script().unwrap().take(filmcraft_project::ScriptTakeId(takes[1])).unwrap();
    assert_eq!(second.source_identity, None);
    assert_eq!(second.marks.len(), 1);

    s.execute(
        "media.relink",
        json!({
            "item":items[1].0,
            "path":moved.join("b.mov").to_string_lossy(),
            "relinkOthers":false,
            "confirmScriptSameFootage":true
        }),
    )
    .unwrap();
    let second = s.project.item(ItemId(script)).unwrap().as_script().unwrap().take(filmcraft_project::ScriptTakeId(takes[1])).unwrap();
    assert!(second.source_identity.is_some());
    assert_eq!(second.marks.len(), 1);
    drop(s);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn auto_relink_reports_script_review_without_blocking_other_sources() {
    for folder_search in [false, true] {
        let root = tmp_dir("auto-relink-script-review");
        let (path, items) = saved_project(&root);
        let mut s = open(&path);
        let script = s.execute("script.importText", json!({"name":"Script","text":"Line"})).unwrap()["item"].as_u64().unwrap();
        let line = s.project.item(ItemId(script)).unwrap().as_script().unwrap().lines[0].id.0;
        let take = s.execute("script.addTake", json!({"item":script,"source":items[0].0,"startLine":line,"endLine":line})).unwrap()["take"].as_u64().unwrap();
        s.execute("script.addMark", json!({"item":script,"take":take,"line":line,"sourceTime":0})).unwrap();
        let take_id = filmcraft_project::ScriptTakeId(take);
        let project = std::sync::Arc::make_mut(&mut s.project);
        project.item_mut(items[0]).unwrap().as_media_mut().unwrap().identity = None;
        project.item_mut(ItemId(script)).unwrap().as_script_mut().unwrap().take_mut(take_id).unwrap().source_identity = None;
        s.execute("file.save", json!({"path":path})).unwrap();
        drop(s);
        let moved = root.join("Moved");
        std::fs::rename(root.join("Media"), &moved).unwrap();
        let mut s = open(&path);
        let original = s.project.item(ItemId(script)).unwrap().as_script().unwrap().take(take_id).unwrap().clone();
        let params = if folder_search {
            json!({"folder":moved.to_string_lossy()})
        } else {
            json!({"from":root.join("Media").to_string_lossy(),"to":moved.to_string_lossy()})
        };
        let result = s.execute("media.autoRelink", params).unwrap();
        assert_eq!(result["relinked"].as_array().unwrap().len(), 1, "{result}");
        assert_eq!(result["relinked"][0]["item"], items[1].0);
        assert_eq!(result["needsReview"].as_array().unwrap().len(), 1);
        assert_eq!(result["needsReview"][0]["item"], items[0].0);
        assert_eq!(result["failed"], json!([]));
        assert_eq!(result["remaining"], json!([items[0].0]));
        assert_eq!(s.project.item(ItemId(script)).unwrap().as_script().unwrap().take(take_id).unwrap(), &original);
        let path_for = |session: &Session| {
            let filmcraft_project::MediaRef::File { path } = &session.project.item(items[1]).unwrap().as_media().unwrap().media else {
                panic!("relinked media must remain file-based");
            };
            std::path::PathBuf::from(path)
        };
        s.execute("edit.undo", json!({})).unwrap();
        assert_eq!(path_for(&s), root.join("Media").join("b.mov"));
        s.execute("edit.redo", json!({})).unwrap();
        assert_eq!(path_for(&s), moved.join("b.mov"));
        drop(s);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn forced_relink_takes_the_new_files_properties() {
    let root = tmp_dir("relink-forced-info");
    let (path, items) = saved_project(&root);
    std::fs::remove_dir_all(root.join("Media")).unwrap();
    // same name, different pictures and a different size
    let other = root.join("Other");
    std::fs::create_dir_all(&other).unwrap();
    make_movie(&other.join("a.mov"), DemoScene::Dunes, W * 2, H * 2, 12);
    let mut s = open(&path);
    s.execute("media.relink", json!({"item": items[0].0, "path": other.join("a.mov").to_string_lossy(), "force": true, "relinkOthers": false})).unwrap();
    let width = s.project.item(items[0]).and_then(|i| i.as_media()).and_then(|m| m.info.video.as_ref().map(|v| v.width));
    assert_eq!(width, Some(W * 2), "the item describes the replacement file");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn make_offline_shows_the_slate_until_relinked() {
    let root = tmp_dir("relink-offline");
    let (path, items) = saved_project(&root);
    let mut s = open(&path);
    let online = frame_rgba(&mut s, 3, 1.0);
    s.execute("project.select", json!({"items": [items[0].0]})).unwrap();
    s.execute("media.makeOffline", json!({})).unwrap();
    let (w, h, px) = frame_rgba(&mut s, 3, 1.0);
    assert!(psnr(&px, &slate_rgba8(w, h, "a.mov", OfflineReason::MadeOffline)) > 40.0);
    let st = s.execute("media.status", json!({"item": items[0].0})).unwrap();
    assert_eq!(st[0]["status"], json!("offline"));
    assert!(root.join("Media/a.mov").exists(), "media stays on disk by default");
    let a = root.join("Media/a.mov").to_string_lossy().into_owned();
    s.execute("media.relink", json!({"item": items[0].0, "path": a})).unwrap();
    assert_eq!(frame_rgba(&mut s, 3, 1.0), online);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn relink_search_does_not_follow_directory_symlinks() {
    use std::os::unix::fs::symlink;

    let root = tmp_dir("relink-no-symlink-walk");
    let inside = root.join("inside");
    let outside = root.join("outside");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(inside.join("kept.mov"), b"kept").unwrap();
    std::fs::write(outside.join("outside.mov"), b"outside").unwrap();
    symlink(&outside, inside.join("loop")).unwrap();
    symlink(outside.join("outside.mov"), inside.join("linked.mov")).unwrap();

    let index = crate::relink::index_folder(&inside, 20_000);
    assert!(index.contains_key("kept.mov"));
    assert!(!index.contains_key("outside.mov"));
    // a symlinked file is still media the user can relink to
    assert!(index.contains_key("linked.mov"));
    let _ = std::fs::remove_dir_all(&root);
}

// Regression test for issue #110: after `file.import` re-imports a file at a path the project
// already listed as offline, `s.offline.missing` must drop that item so the slate and the
// "Media missing" badge clear without reopening the project. Before the fix (the patch in
// `file.import` that calls `crate::relink::refresh(s)`), the slate stayed stale until reopen
// or per-item relink.
#[test]
fn reimport_clears_offline_list_after_path_resolves() {
    let root = tmp_dir("relink-reimport");
    let (path, items) = saved_project(&root);
    let a = root.join("Media/a.mov");

    // Delete a.mov so the saved project now points at a missing file, then reopen:
    // `on_open` → `refresh` → `scan` registers items[0] as missing.
    let online = frame_rgba(&mut open(&path), 3, 1.0);
    std::fs::remove_file(&a).unwrap();
    let mut s = open(&path);
    assert!(s.offline.missing.contains(&items[0]), "setup: a.mov missing on reopen");
    assert_ne!(frame_rgba(&mut s, 3, 1.0), online, "setup: the slate shows while a.mov is missing");

    // Recreate the file at the exact path the project stores, then import. `file.import`
    // must drop items[0] from `s.offline.missing`. Without the fix, the entry stays stale
    // and the user has to reopen or `media.relink` each item.
    make_movie(&a, DemoScene::Aurora, W, H, 12);
    s.execute("file.import", json!({"paths": [a.to_string_lossy()]})).unwrap();
    assert!(!s.offline.missing.contains(&items[0]), "issue #110 — file.import did not refresh s.offline.missing (still contains {:?})", s.offline.missing);
    assert_eq!(s.execute("media.findMissing", json!({})).unwrap()["missing"].as_array().unwrap().len(), 0);
    // and the monitors show the file again, not the cached slate
    assert_eq!(frame_rgba(&mut s, 3, 1.0), online);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn explicit_folder_remaps_normalize_both_prefixes_and_respect_boundaries() {
    assert_eq!(apply_remap(r"C:\shoot\Media\a.mov", r"C:\shoot\Media\", r"D:\archive\Media\"), Some("D:/archive/Media/a.mov".into()));
    assert_eq!(apply_remap("C:/shoot/Media/a.mov", r"C:\shoot\Media", r"D:\archive\Media"), Some("D:/archive/Media/a.mov".into()));
    assert_eq!(apply_remap("C:/shoot/Media2/a.mov", r"C:\shoot\Media", r"D:\archive\Media"), None);
}

/// #1054: an export (or a rendered frame) that draws the offline slate names the offline items it
/// used, with their status, so a headless caller can tell placeholder frames from real ones. Media
/// outside the exported range is not reported.
#[test]
fn export_names_the_offline_media_it_rendered() {
    let root = tmp_dir("relink-export-offline");
    let (path, items) = saved_project(&root);
    let out = |name: &str| root.join(name).to_string_lossy().into_owned();
    let mut s = open(&path);
    let r = s
        .execute("file.exportMedia", json!({"path": out("on.png"), "format": "png", "range": "custom", "startSeconds": 0, "endSeconds": 0.05, "wait": true}))
        .unwrap();
    assert_eq!(r["offlineMedia"], json!([]), "{r}");
    std::fs::remove_file(root.join("Media/a.mov")).unwrap();
    let mut s = open(&path);
    // b.mov (frames 12..24) is still there
    let r = s
        .execute("file.exportMedia", json!({"path": out("b.png"), "format": "png", "range": "custom", "startSeconds": 0.6, "endSeconds": 0.65, "wait": true}))
        .unwrap();
    assert_eq!(r["offlineMedia"], json!([]), "{r}");
    let r = s.execute("file.exportMedia", json!({"path": out("all.wav"), "format": "wav", "wait": true})).unwrap();
    let off = r["offlineMedia"].as_array().unwrap();
    assert_eq!(off.len(), 1, "{r}");
    assert_eq!(off[0]["item"], json!(items[0].0));
    assert_eq!(off[0]["name"], json!("a.mov"));
    assert_eq!(off[0]["status"], json!("missing"));
    assert!(off[0]["path"].as_str().unwrap().ends_with("a.mov"), "{r}");
    // made offline on purpose
    s.execute("media.makeOffline", json!({"items": [items[1].0]})).unwrap();
    let r = s
        .execute("file.exportMedia", json!({"path": out("b2.png"), "format": "png", "range": "custom", "startSeconds": 0.6, "endSeconds": 0.65, "wait": true}))
        .unwrap();
    assert_eq!(
        r["offlineMedia"].as_array().map(|a| a.iter().map(|o| (o["item"].clone(), o["status"].clone())).collect::<Vec<_>>()),
        Some(vec![(json!(items[1].0), json!("offline"))]),
        "{r}"
    );
    // the queue reports it per item
    let r = s
        .execute(
            "export.queue.add",
            json!({"path": out("q.png"), "format": "png", "range": "custom", "startSeconds": 0.6, "endSeconds": 0.65, "start": true, "wait": true}),
        )
        .unwrap();
    assert_eq!(r["items"][0]["offlineMedia"][0]["status"], json!("offline"), "{r}");
    // one rendered frame
    let (_, off) = s.try_render_program_with_offline_at(0.5, s.sequence_rate().tick_of(3)).unwrap();
    assert_eq!(off.iter().map(|o| (o.item, o.status)).collect::<Vec<_>>(), [(items[0].0, "missing")]);
    let (_, off) = s.try_render_program_with_offline_at(0.5, s.sequence_rate().tick_of(30)).unwrap();
    assert!(off.is_empty(), "nothing on the timeline there: {off:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// #1054: `jobs.list` carries an export job's `offlineMedia`, for callers that poll the job (the
/// bridge and MCP long exports) instead of waiting in `file.exportMedia`.
#[test]
fn jobs_list_reports_an_exports_offline_media() {
    let root = tmp_dir("relink-jobs-offline");
    let (path, items) = saved_project(&root);
    std::fs::remove_file(root.join("Media/b.mov")).unwrap();
    let mut s = open(&path);
    let out = root.join("all.wav").to_string_lossy().into_owned();
    let job = s.execute("file.exportMedia", json!({"path": out, "format": "wav", "wait": true})).unwrap()["job"].clone();
    let jobs = s.execute("jobs.list", json!({})).unwrap();
    let j = jobs.as_array().unwrap().iter().find(|j| j["id"] == job).unwrap();
    assert_eq!(j["offlineMedia"][0]["item"], json!(items[1].0), "{j}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn deleting_bin_keeps_subclip_source_but_removes_unused_media() {
    let root = tmp_dir("delete-bin-used-media");
    let (path, items) = saved_project(&root);
    let mut s = open(&path);
    let p = std::sync::Arc::make_mut(&mut s.project);
    let seq = s.state.active_sequence.unwrap();
    let range = filmcraft_time::TimeRange::new(filmcraft_time::Tick::ZERO, p.item(items[0]).unwrap().duration());
    let sub =
        p.add_item("Subclip", filmcraft_project::Label::Iris, filmcraft_project::ItemKind::Subclip { parent: items[0], range, restrict_trims: false }, None);
    for track in p.sequence_mut(seq).unwrap().all_tracks_mut() {
        track.items.retain(|clip| clip.item != items[1]);
        for clip in &mut track.items {
            clip.item = sub;
        }
    }
    let bin = p.add_bin("Sources", None);
    p.move_to_bin(&items, Some(bin)).unwrap();
    let before = s.active_sequence().unwrap().clone();
    s.execute("project.delete", json!({"items": [bin.0, items[0].0, bin.0]})).unwrap();
    assert_eq!(s.active_sequence().unwrap(), &before);
    assert!(s.project.root.find_bin(bin).is_none());
    assert!(s.project.item(items[0]).unwrap().as_media().unwrap().offline);
    assert!(s.project.item(items[1]).is_none());
    assert!(s.project.resolve_media(sub).unwrap().1.offline);
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(s.project.root.parent_of(items[0]), Some(bin));
    assert!(s.project.item(items[1]).is_some());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deleting_sequence_and_its_media_does_not_keep_an_unused_source() {
    let root = tmp_dir("delete-sequence-and-media");
    let (path, items) = saved_project(&root);
    let mut s = open(&path);
    let seq = s.state.active_sequence.unwrap();
    s.execute("project.delete", json!({"items": [seq.0, items[0].0]})).unwrap();
    assert!(s.project.item(seq).is_none());
    assert!(s.project.item(items[0]).is_none());
    assert!(s.project.item(items[1]).is_some());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deleting_subclip_and_source_does_not_keep_an_unused_source() {
    let root = tmp_dir("delete-subclip-and-source");
    let (path, items) = saved_project(&root);
    let mut s = open(&path);
    let seq = s.state.active_sequence.unwrap();
    let p = std::sync::Arc::make_mut(&mut s.project);
    let range = filmcraft_time::TimeRange::new(filmcraft_time::Tick::ZERO, p.item(items[0]).unwrap().duration());
    let sub =
        p.add_item("Subclip", filmcraft_project::Label::Iris, filmcraft_project::ItemKind::Subclip { parent: items[0], range, restrict_trims: false }, None);
    for t in p.sequence_mut(seq).unwrap().all_tracks_mut() {
        for c in &mut t.items {
            if c.item == items[0] {
                c.item = sub;
            }
        }
    }
    s.execute("project.delete", json!({"items": [sub.0, items[0].0]})).unwrap();
    assert!(s.project.item(sub).is_none());
    assert!(s.project.item(items[0]).is_none(), "a removed timeline subclip must not retain its unused source");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deleting_bin_preserves_intermediate_subclip_needed_by_surviving_clip() {
    let root = tmp_dir("delete-intermediate-subclip");
    let (path, items) = saved_project(&root);
    let mut s = open(&path);
    let seq = s.state.active_sequence.unwrap();
    let p = std::sync::Arc::make_mut(&mut s.project);
    let range = filmcraft_time::TimeRange::new(filmcraft_time::Tick::ZERO, p.item(items[0]).unwrap().duration());
    let parent =
        p.add_item("Parent", filmcraft_project::Label::Iris, filmcraft_project::ItemKind::Subclip { parent: items[0], range, restrict_trims: false }, None);
    let outer = p.add_item("Outer", filmcraft_project::Label::Iris, filmcraft_project::ItemKind::Subclip { parent, range, restrict_trims: false }, None);
    for t in p.sequence_mut(seq).unwrap().all_tracks_mut() {
        for c in &mut t.items {
            if c.item == items[0] {
                c.item = outer;
            }
        }
    }
    let bin = p.add_bin("Sources", None);
    p.move_to_bin(&[items[0], parent], Some(bin)).unwrap();
    let before = s.active_sequence().unwrap().clone();
    s.execute("project.delete", json!({"items": [bin.0]})).unwrap();
    assert_eq!(s.active_sequence().unwrap(), &before);
    assert!(s.project.resolve_media(outer).is_some(), "the surviving nested subclip must still resolve");
    assert!(s.project.resolve_media(outer).unwrap().1.offline);
    s.execute("edit.undo", json!({})).unwrap();
    assert_eq!(s.project.root.parent_of(parent), Some(bin));
    let _ = std::fs::remove_dir_all(root);
}

/// Point item `id` at `path` the way a project file from someone else could.
fn set_media_path(s: &mut Session, id: ItemId, path: &str) {
    let p = std::sync::Arc::make_mut(&mut s.project);
    let m = p.item_mut(id).and_then(|i| i.as_media_mut()).unwrap();
    m.media = filmcraft_project::MediaRef::File { path: path.to_string() };
}

// #2782: Make Offline ▸ delete removed whatever file an item's path named.
#[test]
fn make_offline_delete_only_removes_the_media_the_item_was_linked_to() {
    let root = tmp_dir("relink-delete-guard");
    let a = root.join("a.mov");
    make_movie(&a, DemoScene::Aurora, W, H, 12);
    let (mut s, items, _) = session_with(&[&a]);
    let notes = root.join("notes.txt");
    std::fs::write(&notes, b"keep me").unwrap();
    let other = root.join("other.mov");
    make_movie(&other, DemoScene::CityNight, W, H, 12);
    let dir = root.join("folder.mov");
    std::fs::create_dir_all(&dir).unwrap();

    // not media, a different take under the same kind of name, and a folder: all survive
    for victim in [&notes, &other, &dir] {
        set_media_path(&mut s, items[0], &victim.to_string_lossy());
        let r = s.execute("media.makeOffline", json!({"items": [items[0].0], "deleteFiles": true})).unwrap();
        assert_eq!(r["deleted"], json!([]), "{victim:?}");
        assert!(victim.exists(), "{victim:?} was deleted");
    }
    // an item with no recorded identity (a placeholder, an older project) never deletes anything
    set_media_path(&mut s, items[0], &a.to_string_lossy());
    std::sync::Arc::make_mut(&mut s.project).item_mut(items[0]).and_then(|i| i.as_media_mut()).unwrap().identity = None;
    let r = s.execute("media.makeOffline", json!({"items": [items[0].0], "deleteFiles": true})).unwrap();
    assert_eq!(r["deleted"], json!([]), "{r}");
    assert!(a.exists(), "a file with no recorded identity was deleted");
    // the file the item was imported from is deleted
    let id_a = crate::relink::identity_of(&*s.services, &a.to_string_lossy()).unwrap();
    std::sync::Arc::make_mut(&mut s.project).item_mut(items[0]).and_then(|i| i.as_media_mut()).unwrap().identity = Some(id_a);
    set_media_path(&mut s, items[0], &a.to_string_lossy());
    let r = s.execute("media.makeOffline", json!({"items": [items[0].0], "deleteFiles": true})).unwrap();
    assert_eq!(r["deleted"].as_array().map(Vec::len), Some(1), "{r}");
    assert!(!a.exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// Make Offline lets go of the source the pool holds for each of its items at the moment the flag
/// moves, before any view asks for a slate: the command may go on to delete the file itself (an
/// open handle would stop that on Windows), and the file may change unseen while its media is
/// offline, so a source held across the flag change is one no later online read would trust.
#[test]
fn make_offline_lets_go_of_the_sources_of_its_items_at_once() {
    let root = tmp_dir("make-offline-let-go");
    let (a, b) = (root.join("a.mov"), root.join("b.mov"));
    make_movie(&a, DemoScene::Aurora, W, H, 12);
    make_movie(&b, DemoScene::CityNight, W, H, 12);
    let (mut s, items, _) = session_with(&[&a, &b]);
    assert!(
        s.media.cached(items[0]).is_some() && s.media.cached(items[1]).is_some(),
        "the premise: an import leaves the pool holding the file it opened for each item"
    );
    s.execute("media.makeOffline", json!({"items": [items[0].0, items[1].0]})).unwrap();
    assert!(
        s.media.cached(items[0]).is_none() && s.media.cached(items[1]).is_none(),
        "the flag change let go of both sources, before any view asks for either slate"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn new_offline_file_keeps_only_the_file_name() {
    let mut s = Session::default();
    for (given, want) in [
        ("/etc/passwd", "passwd"),
        ("..\\..\\x\\y.mov", "y.mov"),
        ("clip.mov", "clip.mov"),
        ("C:target.mov", "target.mov"),
        ("C:", "Offline.mov"),
        ("/", "Offline.mov"),
        ("..", "Offline.mov"),
    ] {
        let r = s.execute("file.newOfflineFile", json!({"fileName": given})).unwrap();
        let id = ItemId(r["item"].as_u64().unwrap());
        let m = s.project.item(id).unwrap().as_media().unwrap();
        assert_eq!(m.media, filmcraft_project::MediaRef::File { path: want.to_string() }, "{given}");
    }
}

// Offline All must be saved with the project: reopening it should not ask for the files again
// (Premiere behaves this way). It used to only close the dialog, so every open asked again.
#[test]
fn offline_all_is_saved_and_reopening_does_not_ask_again() {
    let root = tmp_dir("relink-offline-all");
    let (path, items) = saved_project(&root);
    std::fs::remove_dir_all(root.join("Media")).unwrap();
    let mut s = open(&path);
    assert!(s.offline.prompt, "setup: missing media asks");
    s.execute("media.offlineAll", json!({})).unwrap();
    assert!(!s.offline.prompt);
    assert!(items.iter().all(|i| s.project.item(*i).unwrap().as_media().unwrap().offline));
    s.execute("file.save", json!({})).unwrap();

    let s = open(&path);
    assert!(!s.offline.prompt, "reopening after Offline All must not show Link Media again");
    assert_eq!(s.offline.missing.len(), 2, "File ▸ Link Media… still lists them");

    // media that goes missing later still asks on the next open
    let mut s = open(&path);
    s.edit("relink b", |p, _| {
        let m = p.item_mut(items[1]).unwrap().as_media_mut().unwrap();
        m.offline = false;
        Ok(())
    })
    .unwrap();
    s.execute("file.save", json!({})).unwrap();
    assert!(open(&path).offline.prompt, "newly missing media asks again");
    let _ = std::fs::remove_dir_all(&root);
}

/// The first video clip of the active sequence: (its media item, its source in-point).
fn first_clip(s: &Session) -> (ItemId, filmcraft_time::Tick) {
    let seq = s.project.sequence(s.state.active_sequence.unwrap()).unwrap();
    let ti = &seq.video_tracks[0].items[0];
    (ti.item, ti.source_in)
}

// An EDL's source times are timecodes. Imported next to its media, a clip lands on the file's
// own time. Imported elsewhere and relinked with Align Timecode, it kept the timecode as media
// time, so it showed the file's last frame.
#[test]
fn edl_media_relinked_with_align_timecode_lands_where_import_puts_it() {
    // The EDL is read at 24 fps. Its file runs at 24 fps, or at 25, where each timecode counts in
    // its own file's frames.
    for (fps, rate) in [(24, FrameRate::FPS_24), (25, FrameRate::FPS_25)] {
        edl_media_relinked_at(fps, rate);
    }
}

/// `A001.mxf` in `media`, `scale` times the tests' size, 2 s at `fps` from 01:00:00:00.
fn edl_media(media: &std::path::Path, scale: u32, fps: i64, rate: FrameRate) -> std::path::PathBuf {
    std::fs::create_dir_all(media).unwrap();
    let file = media.join("A001.mxf");
    make_movie_at(&file, DemoScene::Aurora, scale * W, scale * H, rate, 2 * fps, 3600 * fps);
    file
}

/// An EDL cutting in at 01:00:01:00, one second into `A001.mxf`, written to `dir` and imported into
/// a new session reading files through `services`; with what the import answered.
fn import_edl(dir: &std::path::Path, services: std::sync::Arc<dyn crate::Services>) -> (Session, serde_json::Value) {
    let edl = "TITLE: CUT\nFCM: NON-DROP FRAME\n\n001  A001     V     C        01:00:01:00 01:00:01:12 01:00:00:00 01:00:00:12\n* FROM CLIP NAME: A001.mxf\n";
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("cut.edl"), edl).unwrap();
    let mut s = Session { services, ..Session::default() };
    let r = s.execute("file.import", json!({"paths": [dir.join("cut.edl").to_string_lossy()]})).unwrap();
    (s, r)
}

fn edl_media_relinked_at(fps: i64, rate: FrameRate) {
    let root = tmp_dir(&format!("relink-edl-timecode-{fps}"));
    let media = root.join("Media");
    let file = edl_media(&media, 1, fps, rate);
    let import = |dir: &std::path::Path| import_edl(dir, std::sync::Arc::new(crate::FsServices)).0;

    let mut next_to_media = import(&media);
    assert_eq!(first_clip(&next_to_media).1, FrameRate::FPS_24.tick_of(24), "one second into the {fps} fps file");

    let mut s = import(&root.join("Edit"));
    let (item, _) = first_clip(&s);
    let m = s.execute("media.findMissing", json!({})).unwrap();
    assert_eq!(m["missing"][0]["item"], json!(item.0), "setup: the media is not next to the EDL: {m}");
    // The EDL gives neither a duration nor a picture size, so those checks are off.
    let r = s
        .execute(
            "media.relink",
            json!({"item": item.0, "path": file.to_string_lossy(), "alignTimecode": true, "match": {"duration": false, "metadata": false}}),
        )
        .unwrap();
    assert_eq!(r["remaining"], json!([]), "{r}");
    assert_eq!(first_clip(&s).1, first_clip(&next_to_media).1, "{fps} fps");
    assert_eq!(frame_rgba(&mut s, 6, 1.0).2, frame_rgba(&mut next_to_media, 6, 1.0).2, "same picture at {fps} fps");
    let _ = std::fs::remove_dir_all(&root);
}

// ---- The missing-media check on a worker thread (`MediaCheck::background`, the desktop app) ----

/// The gate a [`SlowMount`] waits at.
#[derive(Default)]
struct Gate {
    open: std::sync::Mutex<bool>,
    opened: std::sync::Condvar,
    /// A worker stopped waiting before the test opened the gate.
    timed_out: std::sync::atomic::AtomicBool,
}

/// The test's hold on a [`Gate`]. Dropped (when the test ends, failing or not) it opens the gate,
/// so no worker is left waiting, and fails the test if a worker gave up waiting meanwhile.
struct Latch(std::sync::Arc<Gate>);

impl Latch {
    fn release(&self) {
        *self.0.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.0.opened.notify_all();
    }
}

impl Drop for Latch {
    fn drop(&mut self) {
        self.release();
        if !std::thread::panicking() {
            assert!(!self.0.timed_out.load(std::sync::atomic::Ordering::SeqCst), "a worker waited at the slow share past its deadline");
        }
    }
}

/// A slow network share: the file system, but asking about a file (`file_size`, `read_range`) on
/// a worker waits until the test opens the gate. By default asking on the thread that runs the
/// commands fails at once, so a check that blocks the interface again fails the test instead of
/// hanging it.
struct SlowMount {
    commands: std::thread::ThreadId,
    /// The thread running the commands may ask (without waiting), for tests that scan there on purpose.
    commands_may_ask: bool,
    /// Only paths containing this wait (None: every path).
    only: Option<&'static str>,
    gate: std::sync::Arc<Gate>,
    asked: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl SlowMount {
    fn wait(&self, path: &str) {
        if std::thread::current().id() == self.commands {
            assert!(self.commands_may_ask, "{path} was asked about on the thread running the commands");
            return;
        }
        if self.only.is_some_and(|only| !path.contains(only)) {
            return;
        }
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.gate.wait();
    }
}

impl Gate {
    /// Wait until the test opens the gate.
    fn wait(&self) {
        let open = self.open.lock().unwrap();
        // bounded, so a test that never opens the gate leaves no thread waiting forever; a timeout
        // is recorded and fails the test ([`Latch`])
        let (open, waited) = self.opened.wait_timeout_while(open, std::time::Duration::from_secs(30), |open| !*open).unwrap();
        drop(open);
        if waited.timed_out() {
            self.timed_out.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// Hold each stat a worker of `s` takes for a proxy's record in flight, after the stat, until the
/// latch is released; and how many such stats were taken.
fn hold_looks(s: &Session) -> (Latch, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let gate = std::sync::Arc::<Gate>::default();
    let looked = std::sync::Arc::<std::sync::atomic::AtomicUsize>::default();
    let (g, n) = (gate.clone(), looked.clone());
    let hook: std::sync::Arc<dyn Fn(&str) + Send + Sync> = std::sync::Arc::new(move |_file: &str| {
        n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        g.wait();
    });
    *s.media_check.in_flight.after_look.lock().unwrap() = Some(hook);
    (Latch(gate), looked)
}

impl crate::Services for SlowMount {
    fn read_file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        crate::FsServices.read_file(path)
    }
    fn write_file(&self, path: &str, data: &[u8]) -> std::io::Result<()> {
        crate::FsServices.write_file(path, data)
    }
    fn file_size(&self, path: &str) -> std::io::Result<u64> {
        self.wait(path);
        crate::FsServices.file_size(path)
    }
    fn read_range(&self, path: &str, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        self.wait(path);
        crate::FsServices.read_range(path, offset, len)
    }
}

/// A session on a [`SlowMount`] with the background check on, the latch on its gate, and how many
/// times a worker asked the mount about a file that waits.
fn slow_session_with(only: Option<&'static str>, commands_may_ask: bool) -> (Session, Latch, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let gate = std::sync::Arc::<Gate>::default();
    let asked = std::sync::Arc::<std::sync::atomic::AtomicUsize>::default();
    let mount = SlowMount { commands: std::thread::current().id(), commands_may_ask, only, gate: gate.clone(), asked: asked.clone() };
    let mut s = Session { services: std::sync::Arc::new(mount), ..Session::default() };
    s.media_check.background = true;
    (s, Latch(gate), asked)
}

/// [`slow_session_with`] where every file waits and the command thread may ask about none.
fn slow_session() -> (Session, Latch, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    slow_session_with(None, false)
}

/// Wait until a worker has asked the mount `n` times. Fails after 10 s instead of hanging.
fn wait_asked(asked: &std::sync::atomic::AtomicUsize, n: usize) {
    let start = std::time::Instant::now();
    while asked.load(std::sync::atomic::Ordering::SeqCst) < n {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "the worker never asked the share");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Services whose file questions panic (a worker that dies).
struct Broken;

impl crate::Services for Broken {
    fn read_file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        crate::FsServices.read_file(path)
    }
    fn write_file(&self, path: &str, data: &[u8]) -> std::io::Result<()> {
        crate::FsServices.write_file(path, data)
    }
    fn file_size(&self, path: &str) -> std::io::Result<u64> {
        panic!("the share went away while asking about {path}")
    }
}

/// [`saved_project`] plus `<root>/Media/c.mov`, imported but used by no sequence. Returns the
/// path, the sequence's items and the spare one.
fn saved_project_with_spare(root: &std::path::Path) -> (String, Vec<ItemId>, ItemId) {
    let media = root.join("Media");
    std::fs::create_dir_all(&media).unwrap();
    let (a, b, c) = (media.join("a.mov"), media.join("b.mov"), media.join("c.mov"));
    make_movie(&a, DemoScene::Aurora, W, H, 12);
    make_movie(&b, DemoScene::CityNight, W, H, 12);
    make_movie(&c, DemoScene::Aurora, W, H, 12);
    let (mut s, items, _) = session_with(&[&a, &b]);
    let r = s.execute("file.import", json!({"paths": [c.to_string_lossy()]})).unwrap();
    let spare = ItemId(r["items"][0].as_u64().unwrap());
    let proj = root.join("Project");
    std::fs::create_dir_all(&proj).unwrap();
    let path = proj.join("p.fcproj").to_string_lossy().into_owned();
    s.execute("file.save", json!({"path": path})).unwrap();
    (path, items, spare)
}

/// A session that opens projects with the background check on.
fn background_session() -> Session {
    let mut s = Session::default();
    s.media_check.background = true;
    s
}

/// The answers a worker gets about `s`'s project, asked on this thread.
fn probe_now(s: &Session) -> std::collections::HashMap<String, bool> {
    let ask = crate::relink::ToAsk::of(&s.project, &s.media, &Default::default());
    crate::relink::probe(&ask, &*s.services, &Default::default(), &std::sync::atomic::AtomicBool::new(false)).unwrap().probes
}

/// Wait until `done`. Fails after 10 s instead of hanging.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "never: {what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Poll until the background check is applied (or dropped). Fails after 10 s instead of hanging.
pub(crate) fn settle(s: &mut Session) {
    let start = std::time::Instant::now();
    while s.media_check_running() {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "the missing-media check never finished");
        std::thread::sleep(std::time::Duration::from_millis(5));
        s.poll_media_check();
    }
}

fn toasts(s: &mut Session) -> Vec<String> {
    s.drain_events()
        .into_iter()
        .filter_map(|e| match e {
            crate::Event::Toast { message, .. } => Some(message),
            _ => None,
        })
        .collect()
}

/// A saved project with every kind of media the check tells apart: a file that is there, one that
/// is missing, one made offline, one whose proxy is missing, and a generator. Returns its path.
fn mixed_project(root: &std::path::Path) -> String {
    use filmcraft_media::MediaSource as _;
    let media = root.join("Media");
    std::fs::create_dir_all(&media).unwrap();
    let files: Vec<std::path::PathBuf> = ["here", "gone", "offline", "proxied"].iter().map(|n| media.join(format!("{n}.mov"))).collect();
    for f in &files {
        make_movie(f, DemoScene::Aurora, W, H, 12);
    }
    let refs: Vec<&std::path::Path> = files.iter().map(|f| f.as_path()).collect();
    let (mut s, items, _) = session_with(&refs);
    let rate = FrameRate::FPS_24;
    let bars = filmcraft_media::generators::GeneratorSource::new(filmcraft_media::Generator::BarsAndTone, 32, 32, rate, rate.tick_of(24));
    let p = std::sync::Arc::make_mut(&mut s.project);
    p.item_mut(items[2]).unwrap().as_media_mut().unwrap().offline = true;
    p.item_mut(items[3]).unwrap().as_media_mut().unwrap().proxy =
        Some(filmcraft_project::MediaRef::File { path: media.join("proxied-proxy.mov").to_string_lossy().into_owned() });
    p.add_item(
        "bars",
        filmcraft_project::Label::Iris,
        filmcraft_project::ItemKind::Media(Box::new(filmcraft_project::MediaClip {
            media: filmcraft_project::MediaRef::Generator(filmcraft_media::Generator::BarsAndTone),
            info: bars.info().clone(),
            interpret: Default::default(),
            mark_in: None,
            mark_out: None,
            markers: vec![],
            offline: false,
            proxy: None,
            proxy_made_from: None,
            identity: None,
            last_read: None,
        })),
        None,
    );
    let proj = root.join("Project");
    std::fs::create_dir_all(&proj).unwrap();
    let path = proj.join("p.fcproj").to_string_lossy().into_owned();
    s.execute("file.save", json!({"path": path})).unwrap();
    std::fs::remove_file(&files[1]).unwrap();
    path
}

#[test]
fn a_background_check_ends_as_the_check_on_the_spot() {
    let root = tmp_dir("relink-background-equal");
    let path = mixed_project(&root);
    let mut now = Session::default();
    let r = now.execute("file.open", json!({"path": path})).unwrap();
    assert!(r["missingMedia"].as_u64().is_some_and(|n| n > 0), "{r}");
    let list = now.execute("media.findMissing", json!({})).unwrap()["missing"].clone();
    let statuses: std::collections::BTreeSet<&str> = list.as_array().unwrap().iter().filter_map(|m| m["status"].as_str()).collect();
    assert_eq!(statuses, ["missing", "offline", "proxyMissing"].into(), "setup: the project has every kind: {list}");
    assert!(now.offline.prompt);

    let mut later = background_session();
    let r = later.execute("file.open", json!({"path": path})).unwrap();
    assert!(r["missingMedia"].is_null(), "a running check is not reported as nothing missing: {r}");
    assert_eq!(r["missingMediaCheck"], "running");
    settle(&mut later);
    assert_eq!(later.offline, now.offline);
    assert_eq!(toasts(&mut later), toasts(&mut now));
    assert_eq!(later.execute("media.findMissing", json!({})).unwrap()["missing"], list);

    // the worker's answers, taken as the scan's, give the scan's list
    let probes = probe_now(&now);
    let answered = crate::relink::scan_items(now.project.items.values(), |path| probes[path]);
    assert_eq!(answered, crate::relink::scan(&now.project, &now.media, &*now.services));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn opening_on_a_slow_share_never_waits_for_the_media_check() {
    let root = tmp_dir("relink-background-slow");
    let (path, items) = saved_project(&root);
    std::fs::remove_file(root.join("Media/b.mov")).unwrap();
    let (mut s, latch, asked) = slow_session();
    // the slow mount fails any file question on this thread, so returning at all shows none was asked here
    let r = s.execute("file.open", json!({"path": path})).unwrap();
    assert!(r["missingMedia"].is_null(), "{r}");
    assert!(s.media_check_running());
    s.poll_media_check();
    assert!(!s.offline.prompt, "nothing is known while the share has not answered");
    assert!(s.offline.missing.is_empty());

    latch.release();
    settle(&mut s);
    assert!(asked.load(std::sync::atomic::Ordering::SeqCst) > 0, "the files were asked about on the worker");
    assert!(s.offline.prompt, "the Link Media dialog is requested once the check is in");
    assert_eq!(s.offline.missing, vec![items[1]]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_check_of_a_replaced_project_is_dropped() {
    let root = tmp_dir("relink-background-stale");
    let (path, _) = saved_project(&root);
    std::fs::remove_file(root.join("Media/b.mov")).unwrap();
    let (mut s, latch, _) = slow_session();
    s.execute("file.open", json!({"path": path})).unwrap();
    s.execute("file.newProject", json!({"name": "Other"})).unwrap();
    toasts(&mut s);
    latch.release();
    settle(&mut s);
    assert_eq!(s.offline, Default::default(), "the new project takes nothing from the old one's check");
    assert!(toasts(&mut s).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_delete_while_the_check_runs_keeps_the_open_question() {
    let root = tmp_dir("relink-background-delete");
    let (path, items, spare) = saved_project_with_spare(&root);
    std::fs::remove_dir_all(root.join("Media")).unwrap();
    let delete = |s: &mut Session| {
        s.state.project_selection = vec![spare];
        s.execute("project.delete", json!({"items": [spare.0]})).unwrap();
    };
    let mut now = open(&path);
    delete(&mut now);
    assert!(now.project.item(spare).is_none(), "setup: media no sequence uses leaves the project");

    let (mut s, latch, _) = slow_session();
    s.execute("file.open", json!({"path": path})).unwrap();
    // deleted while the open's check still waits for the share: the delete starts a check of its own
    delete(&mut s);
    latch.release();
    settle(&mut s);
    assert!(s.project.item(spare).is_none());
    assert!(!s.offline.missing.contains(&spare));
    assert!(items.iter().all(|i| s.offline.missing.contains(i)));
    assert_eq!(s.offline, now.offline, "the open's question survives the check the delete started");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_check_applied_after_an_edit_classifies_the_project_as_it_is_now() {
    let root = tmp_dir("relink-background-edit");
    let (path, items, _) = saved_project_with_spare(&root);
    std::fs::remove_dir_all(root.join("Media")).unwrap();
    // an edit that starts no check: the first clip's media is made offline on purpose
    let make_offline = |s: &mut Session| {
        s.edit("Offline", |p, _| {
            p.item_mut(items[0]).unwrap().as_media_mut().unwrap().offline = true;
            Ok(())
        })
        .unwrap();
    };
    let mut now = open(&path);
    make_offline(&mut now);
    let expected = crate::relink::refresh(&mut now);
    let still_missing = expected.iter().filter(|m| m.status == "missing").count();
    assert!(still_missing < expected.len(), "setup: the edit moved one item from missing to offline");

    let (mut s, latch, _) = slow_session();
    s.execute("file.open", json!({"path": path})).unwrap();
    make_offline(&mut s);
    assert!(s.media_check_running(), "the edit leaves the open's check running");
    latch.release();
    settle(&mut s);
    assert_eq!(s.offline.missing, now.offline.missing);
    let said = toasts(&mut s);
    assert!(said.iter().any(|t| t.starts_with(&format!("{still_missing} media file(s) are missing"))), "counted on the project as it is now: {said:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_path_linked_while_the_check_runs_is_asked_about_on_a_worker() {
    let root = tmp_dir("relink-background-linked");
    let (path, items) = saved_project(&root);
    std::fs::remove_file(root.join("Media/b.mov")).unwrap();
    let elsewhere = root.join("Elsewhere/b.mov");
    std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
    make_movie(&elsewhere, DemoScene::CityNight, W, H, 12);

    let (mut s, latch, _) = slow_session();
    s.execute("file.open", json!({"path": path})).unwrap();
    // the project gains a path the open's worker never asked about
    s.edit("Link", |p, _| {
        p.item_mut(items[1]).unwrap().as_media_mut().unwrap().media = filmcraft_project::MediaRef::File { path: elsewhere.to_string_lossy().into_owned() };
        Ok(())
    })
    .unwrap();
    latch.release();
    // the mount fails any question on this thread, so polling asks a worker about the new path
    settle(&mut s);
    assert!(s.offline.missing.is_empty(), "{:?}", s.offline.missing);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_check_whose_worker_dies_keeps_the_list_and_says_so() {
    let root = tmp_dir("relink-background-panic");
    let (path, _) = saved_project(&root);
    let mut s = Session { services: std::sync::Arc::new(Broken), ..Session::default() };
    s.media_check.background = true;
    s.execute("file.open", json!({"path": path})).unwrap();
    let before = s.offline.clone();
    s.drain_events();
    settle(&mut s);
    assert_eq!(s.offline, before, "nothing is concluded from a check that did not finish");
    assert!(s.drain_events().iter().any(|e| matches!(e, crate::Event::Toast { error: true, .. })), "the user is told the check failed");
    let _ = std::fs::remove_dir_all(&root);
}

/// After a check that did not finish the missing list is not complete: Offline All checks on the
/// spot instead of acting on it (and reporting nothing made offline).
#[test]
fn offline_all_after_a_check_that_died_checks_on_the_spot() {
    let root = tmp_dir("relink-background-panic-offline-all");
    let (path, items) = saved_project(&root);
    std::fs::remove_file(root.join("Media/a.mov")).unwrap();
    let mut s = Session { services: std::sync::Arc::new(Broken), ..Session::default() };
    s.media_check.background = true;
    s.execute("file.open", json!({"path": path})).unwrap();
    settle(&mut s);
    assert!(s.offline.missing.is_empty(), "setup: the check died, so nothing is listed");
    // the share is back
    s.services = std::sync::Arc::new(crate::FsServices);
    let r = s.execute("media.offlineAll", json!({})).unwrap();
    assert!(s.project.item(items[0]).unwrap().as_media().unwrap().offline, "the missing file is made offline: {r}");
    assert!(r["offline"].as_array().unwrap().contains(&json!(items[0].0)), "{r}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn finding_missing_media_while_the_check_runs_replaces_its_older_answers() {
    let root = tmp_dir("relink-background-superseded");
    let (path, items) = saved_project(&root);
    let a = root.join("Media/a.mov");
    std::fs::remove_file(&a).unwrap();
    let (mut s, latch, asked) = slow_session_with(Some("b.mov"), true);
    s.execute("file.open", json!({"path": path})).unwrap();
    // the worker has its answer about a.mov (missing) and waits on b.mov
    wait_asked(&asked, 1);
    make_movie(&a, DemoScene::Aurora, W, H, 12);
    let list = s.execute("media.findMissing", json!({})).unwrap()["missing"].clone();
    assert_eq!(list, json!([]), "setup: the scan on the spot sees a.mov back");
    assert!(!s.media_check_running(), "the scan on the spot takes over the open's check");
    assert!(!s.offline.prompt, "the open's question is answered with the fresh list");
    latch.release();
    settle(&mut s);
    assert!(!s.offline.missing.contains(&items[0]), "the older answer never comes back");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_reimport_before_the_open_check_lands_drops_the_cached_slate() {
    let root = tmp_dir("relink-background-reimport");
    let (path, items) = saved_project(&root);
    let a = root.join("Media/a.mov");
    let online = frame_rgba(&mut open(&path), 3, 1.0);
    std::fs::remove_file(&a).unwrap();
    let (mut s, latch, _) = slow_session_with(Some("b.mov"), true);
    s.execute("file.open", json!({"path": path})).unwrap();
    assert!(s.offline.missing.is_empty(), "setup: the open's check has not landed");
    assert_ne!(frame_rgba(&mut s, 3, 1.0), online, "setup: the monitor caches the slate while a.mov is missing");

    make_movie(&a, DemoScene::Aurora, W, H, 12);
    s.execute("file.import", json!({"paths": [a.to_string_lossy()]})).unwrap();
    // a view renders after the import, before the check lands: what it caches is keyed to this revision
    frame_rgba(&mut s, 3, 1.0);
    let imported = s.revision;
    latch.release();
    settle(&mut s);
    assert!(!s.offline.missing.contains(&items[0]));
    assert!(s.revision > imported, "media coming back moves the view on, so no picture cached before it is reused");
    assert_eq!(frame_rgba(&mut s, 3, 1.0), online, "the monitors show the file again, not the cached slate");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn offline_all_while_the_check_runs_acts_on_every_missing_file() {
    let root = tmp_dir("relink-background-offline-all");
    let (path, items) = saved_project(&root);
    std::fs::remove_dir_all(root.join("Media")).unwrap();
    let (mut s, latch, asked) = slow_session_with(None, true);
    s.execute("file.open", json!({"path": path})).unwrap();
    // the open's worker is held at the share: nothing is listed yet
    wait_asked(&asked, 1);
    assert!(s.offline.missing.is_empty(), "setup: the open's check has not landed");

    let r = s.execute("media.offlineAll", json!({})).unwrap();
    assert!(!s.media_check_running(), "the command takes over the open's check");
    for item in &items {
        assert!(s.project.item(*item).unwrap().as_media().unwrap().offline, "{item:?} is made offline: {r}");
        assert!(r["offline"].as_array().unwrap().contains(&json!(item.0)), "{r}");
    }
    assert!(!s.offline.prompt);
    latch.release();
    settle(&mut s);
    assert!(!s.offline.prompt, "the open's question does not come back after Offline All");
    let _ = std::fs::remove_dir_all(&root);
}

/// A share stuck on one file: however often the check of a project on it is replaced (opened, then
/// a new project, again and again), one call about that file is in flight, a replaced check's
/// worker waiting for it leaves, and the last check lands once the share answers.
#[test]
fn replacing_a_check_stuck_on_a_share_asks_it_once() {
    let root = tmp_dir("relink-background-stuck");
    let (path, items) = saved_project(&root);
    std::fs::remove_file(root.join("Media/a.mov")).unwrap();
    let (mut s, latch, asked) = slow_session_with(Some("b.mov"), false);
    let waiting = |s: &Session| s.media_check.in_flight.waiting();
    s.execute("file.open", json!({"path": path})).unwrap();
    wait_asked(&asked, 1);
    for _ in 0..4 {
        s.execute("file.newProject", json!({"name": "Other"})).unwrap();
        s.poll_media_check();
        wait_until("the replaced check's worker leaves", || waiting(&s) == 0);
        s.execute("file.open", json!({"path": path})).unwrap();
        wait_until("the new check waits for the answer in flight", || waiting(&s) == 1);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1, "b.mov is asked about once, by the first check");
    }
    latch.release();
    settle(&mut s);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1, "the last check took the first one's answer");
    assert_eq!(s.offline.missing, vec![items[0]]);
    assert!(s.offline.prompt);
    let _ = std::fs::remove_dir_all(&root);
}

/// Open the project of [`saved_project`] in `s` with a.mov missing, give its item a proxy made from
/// the file, then put a.mov back: the item and a.mov.
fn proxy_back(s: &mut Session, root: &std::path::Path) -> (ItemId, std::path::PathBuf) {
    let (path, items) = saved_project(root);
    let a = root.join("Media/a.mov");
    std::fs::remove_file(&a).unwrap();
    s.execute("file.open", json!({"path": path})).unwrap();
    settle(s);
    assert_eq!(s.offline.missing, vec![items[0]], "setup: a.mov is missing");
    let m = std::sync::Arc::make_mut(&mut s.project).item_mut(items[0]).unwrap().as_media_mut().unwrap();
    // a proxy made from the file read before; the file that comes back has not been read
    m.proxy_made_from = Some(filmcraft_project::FileRecord { file: a.to_string_lossy().into_owned(), stamp: None, identity: None });
    m.last_read = None;
    make_movie(&a, DemoScene::Aurora, W, H, 12);
    (items[0], a)
}

/// Import a new movie `name` into `s`'s project, which checks the project again.
fn import(s: &mut Session, root: &std::path::Path, name: &str) {
    let file = root.join("Media").join(name);
    make_movie(&file, DemoScene::CityNight, W, H, 12);
    s.execute("file.import", json!({"paths": [file.to_string_lossy()]})).unwrap();
}

/// The desktop can poll while the worker is held at the returned file's proxy preflight.
#[test]
fn polling_returns_while_returned_media_proxy_preflight_is_held() {
    let root = tmp_dir("relink-background-proxy-back");
    let mut s = background_session();
    let (item, _) = proxy_back(&mut s, &root);
    let (preflight, looked) = hold_looks(&s);
    import(&mut s, &root, "c.mov");
    wait_asked(&looked, 1);

    crate::media_watch::LOOKED_HERE.with(|n| n.set(0));
    let revision = s.revision;
    s.poll_media_check();
    assert!(s.media_check_running(), "poll returned while the preflight was held");
    assert!(s.offline.missing.contains(&item), "the check has yet to land");

    preflight.release();
    settle(&mut s);
    assert!(!s.offline.missing.contains(&item), "a.mov came back");
    assert!(s.revision > revision, "the returned media invalidated cached frames");
    assert_eq!(crate::media_watch::LOOKED_HERE.with(std::cell::Cell::get), 0, "no stat was taken on the polling thread");
    assert!(s.jobs.iter().any(|j| j.label == "Checking proxies are up to date"), "the file is read anew for its proxy");
    let _ = std::fs::remove_dir_all(&root);
}

/// The desktop opens a project with a proxied file on a share that is slow: `file.open` returns
/// with no stat taken on its thread, the open's check takes it on its worker, and until it lands the
/// original plays. Then the proxy of a file as saved plays, and a file written over since is read
/// anew and plays itself.
#[test]
fn opening_takes_no_stat_on_the_calling_thread() {
    for written_over in [false, true] {
        let root = tmp_dir("relink-background-open");
        let (a, proxy) = (root.join("a.mov"), root.join("proxy.mov"));
        make_movie(&a, DemoScene::Aurora, W, H, 12);
        make_movie(&proxy, DemoScene::CityNight, W / 2, H / 2, 12);
        let (mut s, items, _) = session_with(&[&a]);
        let item = items[0];
        s.execute("media.attachProxies", json!({"item": item.0, "path": proxy.to_string_lossy()})).unwrap();
        s.execute("media.toggleProxies", json!({"enabled": true})).unwrap();
        let saved = root.join("p.fcproj").to_string_lossy().into_owned();
        s.execute("file.saveAs", json!({"path": saved})).unwrap();
        if written_over {
            make_movie(&a, DemoScene::Aurora, W, H, 24);
        }
        // a proxy's pictures are its own size (its source's info is the original's)
        let plays_proxy = |s: &Session| {
            let frame = s.source(item).unwrap().video_frame(filmcraft_media::FrameRequest { time: filmcraft_time::Tick::ZERO, scale: 1.0 }).unwrap();
            frame.width == W / 2
        };
        let reads_anew = |s: &Session| s.jobs.iter().filter(|j| j.label == "Checking proxies are up to date").count();
        let before = reads_anew(&s);
        s.media_check.background = true;
        let (looks, looked) = hold_looks(&s);

        crate::media_watch::LOOKED_HERE.with(|n| n.set(0));
        s.execute("file.open", json!({"path": saved})).unwrap();
        assert_eq!(crate::media_watch::LOOKED_HERE.with(std::cell::Cell::get), 0, "file.open took no stat on the calling thread");
        assert!(s.media_check_running(), "the open's check runs on its worker");
        assert!(!plays_proxy(&s), "until the stat lands the original plays");
        wait_asked(&looked, 1);

        looks.release();
        settle(&mut s);
        assert_eq!(crate::media_watch::LOOKED_HERE.with(std::cell::Cell::get), 0, "nor did applying the check");
        assert_eq!(plays_proxy(&s), !written_over, "the proxy of the file as saved plays; a file written over plays itself");
        assert_eq!(reads_anew(&s) > before, written_over, "only a file written over since is read anew");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn items_sharing_a_path_get_one_answer() {
    let root = tmp_dir("relink-shared-path");
    let media = root.join("Media");
    std::fs::create_dir_all(&media).unwrap();
    let (a, b) = (media.join("a.mov"), media.join("b.mov"));
    make_movie(&a, DemoScene::Aurora, W, H, 12);
    make_movie(&b, DemoScene::CityNight, W, H, 12);
    let (mut s, items, _) = session_with(&[&a, &b]);
    let shared = s.project.item(items[0]).unwrap().as_media().unwrap().media.clone();
    std::sync::Arc::make_mut(&mut s.project).item_mut(items[1]).unwrap().as_media_mut().unwrap().media = shared;
    std::fs::remove_file(&a).unwrap();

    let probes = probe_now(&s);
    assert_eq!(probes.len(), 1, "one answer per path per check");
    let list = crate::relink::scan_items(s.project.items.values(), |path| probes[path]);
    assert_eq!(list.len(), 2, "{list:?}");
    assert_eq!(list[0].status, list[1].status);
    assert_eq!(list, crate::relink::scan(&s.project, &s.media, &*s.services));
    let _ = std::fs::remove_dir_all(&root);
}

/// The file system, with reads of a file's first MiB, where its identity starts, still loading (the
/// browser fetching them); every other read is served.
struct IdentityLoading;

impl crate::Services for IdentityLoading {
    fn read_file(&self, path: &str) -> std::io::Result<Vec<u8>> {
        crate::FsServices.read_file(path)
    }
    fn write_file(&self, path: &str, data: &[u8]) -> std::io::Result<()> {
        crate::FsServices.write_file(path, data)
    }
    fn reader(&self, path: &str) -> Option<std::io::Result<filmcraft_media::SharedReader>> {
        let opened = crate::FsServices.reader(path)?;
        Some(opened.map(|r| std::sync::Arc::new(HeadLoading(r)) as filmcraft_media::SharedReader))
    }
}

struct HeadLoading(filmcraft_media::SharedReader);

impl filmcraft_media::ByteReader for HeadLoading {
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        if offset == 0 && buf.len() == crate::relink::FINGERPRINT_SPAN {
            return Err(filmcraft_media::pending::would_block());
        }
        self.0.read_at(offset, buf)
    }
    fn modified(&self) -> Option<std::time::SystemTime> {
        self.0.modified()
    }
}

/// An EDL's media file whose identity is still loading when the EDL is imported (the browser) is
/// linked as one whose identity reads: online, with its own info, and the EDL's timecode on the
/// file's own time. Its identity is unknown until the file is next read.
#[test]
fn edl_media_whose_identity_is_still_loading_is_linked() {
    let root = tempfile::tempdir().unwrap();
    let media = root.path().join("Media");
    let file = edl_media(&media, 4, 24, FrameRate::FPS_24);
    let size = std::fs::metadata(&file).unwrap().len();
    assert!(size > 2 * crate::relink::FINGERPRINT_SPAN as u64, "the identity reads a whole first MiB: {size} bytes");
    let _ = filmcraft_media::pending::take();
    let (s, r) = import_edl(&media, std::sync::Arc::new(IdentityLoading));
    assert!(filmcraft_media::pending::take(), "the identity's read was still loading");
    let document = &r["documents"][0];
    assert_eq!((&document["linkedMedia"], &document["offlineMedia"]), (&json!(1), &json!([])), "{r}");
    let (item, source_in) = first_clip(&s);
    assert_eq!(source_in, FrameRate::FPS_24.tick_of(24), "one second into the file, on its own time");
    let m = s.project.item(item).unwrap().as_media().unwrap();
    assert!(!m.offline, "online");
    assert_eq!(m.info.video.as_ref().map(|v| v.width), Some(4 * W), "the file's own info");
    assert_eq!(m.identity, None, "its identity unknown");
    assert_eq!(m.last_read.as_ref().map(|read| read.identity), Some(None), "in its record too");
}

/// An interchange import's read of a media file is the latest at its path too: the list imported
/// again once its file was written over, a history change makes the proxy of the clip imported
/// before stale.
#[test]
fn an_edl_imported_again_over_its_file_written_over_is_the_latest_read_of_it() {
    let root = tempfile::tempdir().unwrap();
    let media = root.path().join("Media");
    let file = edl_media(&media, 1, 24, FrameRate::FPS_24);
    let (mut s, _) = import_edl(&media, std::sync::Arc::new(crate::FsServices));
    let (item, _) = first_clip(&s);
    let proxy = media.join("proxy.mov");
    make_movie_at(&proxy, DemoScene::Plasma, W / 4, H / 4, FrameRate::FPS_24, 48, 3600 * 24);
    s.execute("media.attachProxies", json!({"item": item.0, "path": proxy.to_string_lossy()})).unwrap();
    let stale = |s: &mut Session| s.execute("media.status", json!({"item": item.0})).unwrap()[0]["proxy"]["stale"].as_bool().unwrap();
    assert!(!stale(&mut s));
    let other = root.path().join("other.mxf");
    make_movie_at(&other, DemoScene::CityNight, W, H, FrameRate::FPS_24, 48, 3600 * 24);
    std::fs::rename(&other, &file).unwrap();
    s.execute("file.import", json!({"paths": [media.join("cut.edl").to_string_lossy()]})).unwrap();
    s.undo().unwrap();
    assert!(stale(&mut s), "the list imported again read another file at the clip's path");
}

/// A share stuck on the stat a worker takes for a proxy's record: a check replacing that one makes
/// no other call about the same file while the stat is in flight (it waits for the stat to end), and
/// lands once it has.
#[test]
fn replacing_a_check_stuck_on_a_proxys_stat_asks_nothing_more_of_the_file() {
    let root = tmp_dir("relink-background-stuck-look");
    let (mut s, mount, asked) = slow_session_with(Some("a.mov"), true);
    // the mount only counts the workers' calls about a.mov
    mount.release();
    let (item, _) = proxy_back(&mut s, &root);
    let (looks, looked) = hold_looks(&s);
    import(&mut s, &root, "c.mov");
    wait_until("the worker takes a.mov's stat", || looked.load(std::sync::atomic::Ordering::SeqCst) == 1);
    let before = asked.load(std::sync::atomic::Ordering::SeqCst);
    // another import replaces the check
    import(&mut s, &root, "d.mov");
    wait_until("the new check waits for the stat in flight", || s.media_check.in_flight.waiting() == 1);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), before, "no call about a.mov while its stat is in flight");
    looks.release();
    settle(&mut s);
    assert!(!s.offline.missing.contains(&item), "a.mov came back");
    assert!(s.jobs.iter().any(|j| j.label == "Checking proxies are up to date"), "the file is read anew for its proxy");
    let _ = std::fs::remove_dir_all(&root);
}

/// The file at a path coming back is replaced and the media watcher reads it while the check's
/// worker, its stat of the file before already taken, is held up: the watcher's newer read stands,
/// and the older stat does not replace it.
#[test]
fn a_read_made_while_the_check_runs_stands_over_the_workers_older_stat() {
    let root = tmp_dir("relink-background-newer-read");
    let mut s = background_session();
    let (item, a) = proxy_back(&mut s, &root);
    let (looks, looked) = hold_looks(&s);
    import(&mut s, &root, "c.mov");
    wait_until("the worker takes a.mov's stat", || looked.load(std::sync::atomic::Ordering::SeqCst) == 1);
    // a.mov is written over, and read as the media watcher reads it, for every item on its path
    make_movie(&a, DemoScene::CityNight, W, H, 24);
    let read = crate::media_pool::read_record(&a.to_string_lossy(), &*s.services, crate::media_pool::Identify::IfReadable).unwrap();
    assert!(read.identity.is_some(), "setup: the read identifies the file");
    let stored = crate::media_watch::proxied_path(&s.project, item).unwrap().to_string();
    s.media_stamps.entry(stored).or_default().read = Some(read.clone());
    std::sync::Arc::make_mut(&mut s.project).item_mut(item).unwrap().as_media_mut().unwrap().last_read = Some(read.clone());
    looks.release();
    settle(&mut s);
    assert!(!s.offline.missing.contains(&item), "a.mov came back");
    let m = s.project.item(item).unwrap().as_media().unwrap();
    assert_eq!(m.last_read.as_ref(), Some(&read), "the newer read stands");
    assert!(!s.jobs.iter().any(|j| j.label == "Checking proxies are up to date"), "nothing is read anew from the older stat");
    let _ = std::fs::remove_dir_all(&root);
}
