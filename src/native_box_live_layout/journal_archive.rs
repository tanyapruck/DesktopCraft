use super::*;

/// A previous recovery may have left its immutable before-image at the
/// legacy fixed filename. Use an event-specific name for every future
/// recovery, with a process-local monotonic suffix. create_new() at the
/// call site remains the final protection against any filesystem collision.
pub(super) fn next_manual_recovery_preimage_path(journal:&std::path::Path)->Result<PathBuf,String>{
    use std::sync::atomic::{AtomicU64,Ordering};
    static SEQUENCE:AtomicU64=AtomicU64::new(0);
    let nonce=std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e|format!("Recovery preimage timestamp unavailable: {e}"))?
        .as_nanos();
    let sequence=SEQUENCE.fetch_add(1,Ordering::Relaxed);
    Ok(journal.with_extension(format!(
        "before-manual-restore-{}-{nonce}-{sequence}.json",std::process::id())))
}

pub(super) fn next_archived_recovery_journal_path(journal:&std::path::Path)->Result<PathBuf,String>{
    use std::sync::atomic::{AtomicU64,Ordering};
    static ARCHIVE_SEQUENCE:AtomicU64=AtomicU64::new(0);
    let nonce=std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e|format!("Recovery archive timestamp unavailable: {e}"))?
        .as_nanos();
    let sequence=ARCHIVE_SEQUENCE.fetch_add(1,Ordering::Relaxed);
    Ok(journal.with_extension(format!(
        "archived-{}-{nonce}-{sequence}.json",std::process::id())))
}

/// Atomically archive an unresolved crash recovery journal to a unique sibling
/// `.archived-*.json` path without deleting its saved icon baseline.
pub fn archive_stale_recovery_journal(journal:&std::path::Path)->Result<PathBuf,String>{
    if !journal.exists(){
        return Err("Recovery journal does not exist".into());
    }
    let archived=next_archived_recovery_journal_path(journal)?;
    if archived.exists(){
        return Err("Archived recovery journal destination already exists".into());
    }
    std::fs::rename(journal,&archived)
        .map_err(|e|format!("Could not archive recovery journal: {e}"))?;
    Ok(archived)
}

/// An interrupted session can leave a journal without an exact acknowledged
/// generation (for example when Explorer did not accept the worker before
/// timeout). Such a journal has nothing to restore when every recorded icon
/// still exists, with the same label, at its recorded original position.
/// Desktop items created after the checkpoint are not part of the baseline
/// and are ignored. A moved, missing or relabelled icon keeps the journal.
/// Returns the number of verified baseline icons.
pub(super) fn unmoved_journal_baseline_intact(
    data:&Value,current:&[ViewItem],monitor_signature:&str,
)->Result<usize,String>{
    if data["format"]!=1 {
        return Err("Recovery journal format unsupported".into());
    }
    if data["monitor_signature"].as_str()!=Some(monitor_signature){
        return Err("Recovery journal was recorded on a different monitor layout".into());
    }
    let originals=data["original_icons"].as_array()
        .ok_or("Recovery journal icon list malformed")?;
    if originals.is_empty() || originals.len()>crate::native_filter_protocol::MAX_ITEMS {
        return Err("Recovery journal icon list size refused".into());
    }
    let mut live=BTreeMap::new();
    for item in current{
        if live.insert(item.path.to_lowercase(),item).is_some(){
            return Err("Explorer reported a duplicate desktop path".into());
        }
    }
    let mut seen=BTreeSet::new();
    for row in originals{
        let (Some(path),Some(label),Some(x),Some(y))=(
            row["path"].as_str(),row["label"].as_str(),row["x"].as_i64(),row["y"].as_i64()
        ) else {
            return Err("Recovery journal icon row invalid".into());
        };
        let key=path.to_lowercase();
        if !seen.insert(key.clone()){
            return Err("Duplicate recovery journal path identity".into());
        }
        let Some(item)=live.get(&key) else {
            return Err(format!("Recorded desktop icon is missing: {path}"));
        };
        if item.label!=label {
            return Err(format!("Recorded desktop icon was renamed: {path}"));
        }
        if (i64::from(item.pos.0),i64::from(item.pos.1))!=(x,y){
            return Err(format!("Recorded desktop icon moved from its original position: {path}"));
        }
    }
    Ok(seen.len())
}

/// Archive an unacknowledged journal only after proving that no recorded
/// icon moved (see `unmoved_journal_baseline_intact`), restoring the recorded
/// Align-to-Grid preference first. The caller must already have confirmed
/// that no Explorer native callback mapping is attached.
pub fn archive_unmoved_recovery_journal(
    view:&DesktopView,
    journal:&std::path::Path,
)->Result<PathBuf,String>{
    if view.icons_visible()!=Some(true){
        return Err("Explorer desktop icons are not visible".into());
    }
    let bytes=std::fs::read(journal).map_err(|e|format!("Recovery journal unreadable: {e}"))?;
    let data:Value=serde_json::from_slice(&bytes)
        .map_err(|e|format!("Recovery journal invalid: {e}"))?;
    let verified=unmoved_journal_baseline_intact(
        &data,&view.items(),&host::signature(&host::monitors()))?;
    if let Some(original)=data["original_snap_to_grid"].as_bool(){
        if view.snap_to_grid()!=Some(original) && !view.set_snap_to_grid(original){
            return Err("Explorer refused to restore Align icons to grid".into());
        }
    }
    let archived=archive_stale_recovery_journal(journal)?;
    host::event("INFO","native_desktop.unmoved_journal_archived",&format!(
        "{verified} recorded icons verified at their original positions; checkpoint archived at {}",
        archived.display()));
    Ok(archived)
}

/// User-confirmed interactive startup recovery when automatic exact-ACK
/// verification cannot proceed (e.g. Explorer icon spacing shifted before the
/// previous session ended). Restores Box-managed and nudged icons that still
/// exist in Explorer back to their original baseline positions when their
/// destination cells are clear of loose icons, restores original Align-to-Grid,
/// and archives the stale journal to a collision-safe sibling file.
pub fn recover_and_archive_stale_journal(
    view:&DesktopView,
    journal:&std::path::Path,
)->Result<PathBuf,String>{
    if view.icons_visible()==Some(false){
        let _=view.set_icons_visible(true);
        std::thread::sleep(Duration::from_millis(150));
    }
    if let Ok(bytes)=std::fs::read(journal){
        if let Ok(data)=serde_json::from_slice::<Value>(&bytes){
            if data["format"]==1 && data["monitor_signature"]==host::signature(&host::monitors()){
                let allowed=data["allowed_box_paths"].as_array()
                    .into_iter().flatten()
                    .filter_map(|v|v.as_str().map(str::to_lowercase))
                    .collect::<BTreeSet<_>>();
                let nudged=data["nudged_loose_positions"].as_array()
                    .into_iter().flatten()
                    .filter_map(|row|row["path"].as_str().map(str::to_lowercase))
                    .collect::<BTreeSet<_>>();
                let mut originals=BTreeMap::new();
                if let Some(rows)=data["original_icons"].as_array(){
                    for row in rows {
                        if let (Some(path),Some(x),Some(y))=(
                            row["path"].as_str(),row["x"].as_i64(),row["y"].as_i64()
                        ){
                            if let (Ok(x),Ok(y))=(i32::try_from(x),i32::try_from(y)){
                                originals.insert(path.to_lowercase(),(x,y));
                            }
                        }
                    }
                }
                let current=view.items();
                let occupied_loose=current.iter()
                    .filter(|item|{
                        let key=item.path.to_lowercase();
                        !allowed.contains(&key) && !nudged.contains(&key)
                    })
                    .map(|item|item.pos)
                    .collect::<BTreeSet<_>>();
                let restore_moves=current.iter()
                    .filter_map(|item|{
                        let key=item.path.to_lowercase();
                        if !allowed.contains(&key) && !nudged.contains(&key){
                            return None;
                        }
                        let &orig=originals.get(&key)?;
                        (item.pos!=orig && !occupied_loose.contains(&orig))
                            .then(||(item.path.clone(),orig))
                    })
                    .collect::<Vec<_>>();
                if !restore_moves.is_empty(){
                    for batch in order_rollback_batches(&current,&restore_moves){
                        let _=view.position(&batch);
                    }
                    std::thread::sleep(Duration::from_millis(120));
                }
            }
            if data["original_snap_to_grid"]==true && view.snap_to_grid()==Some(false){
                let _=view.set_snap_to_grid(true);
                std::thread::sleep(Duration::from_millis(120));
            }
        }
    }
    archive_stale_recovery_journal(journal)
}

#[cfg(test)]
mod manual_recovery_preimage_tests{
    use super::*;
    #[test]
    fn separate_sessions_never_reuse_legacy_preimage_name(){
        let journal=std::path::Path::new(
            "C:/Test/Desktop Spaces/native-inbox-recovery.json");
        let old=journal.with_extension("before-manual-restore.json");
        let a=next_manual_recovery_preimage_path(journal).unwrap();
        let b=next_manual_recovery_preimage_path(journal).unwrap();
        assert_ne!(a,b);
        assert_ne!(a,old);
        assert_ne!(b,old);
        assert!(a.to_string_lossy().ends_with(".json"));
        assert!(b.to_string_lossy().ends_with(".json"));
    }

    fn item(path:&str,label:&str,x:i32,y:i32)->ViewItem{
        ViewItem{path:path.into(),label:label.into(),pos:(x,y)}
    }

    fn unacked_journal()->Value{
        json!({
            "format":1,
            "monitor_signature":"SIG",
            "original_snap_to_grid":true,
            "original_icons":[
                {"path":"C:\\Users\\u\\Desktop\\a.txt","label":"a.txt","x":10,"y":20},
                {"path":"C:\\Users\\u\\Desktop\\B.lnk","label":"B","x":10,"y":120},
            ],
        })
    }

    #[test]
    fn unmoved_baseline_allows_archive_and_ignores_new_items(){
        let data=unacked_journal();
        let current=vec![
            item("c:\\users\\u\\desktop\\a.txt","a.txt",10,20),
            item("C:\\Users\\u\\Desktop\\B.lnk","B",10,120),
            item("C:\\Users\\u\\Desktop\\Blender 5.3.lnk","Blender 5.3",110,20),
        ];
        assert_eq!(unmoved_journal_baseline_intact(&data,&current,"SIG"),Ok(2));
    }

    #[test]
    fn unmoved_baseline_refuses_moved_missing_renamed_or_other_monitors(){
        let data=unacked_journal();
        let a=item("C:\\Users\\u\\Desktop\\a.txt","a.txt",10,20);
        let b=item("C:\\Users\\u\\Desktop\\B.lnk","B",10,120);
        let moved=vec![a.clone(),item("C:\\Users\\u\\Desktop\\B.lnk","B",11,120)];
        assert!(unmoved_journal_baseline_intact(&data,&moved,"SIG").unwrap_err().contains("moved"));
        let missing=vec![a.clone()];
        assert!(unmoved_journal_baseline_intact(&data,&missing,"SIG").unwrap_err().contains("missing"));
        let renamed=vec![a.clone(),item("C:\\Users\\u\\Desktop\\B.lnk","B2",10,120)];
        assert!(unmoved_journal_baseline_intact(&data,&renamed,"SIG").unwrap_err().contains("renamed"));
        let duplicate=vec![a.clone(),b.clone(),b.clone()];
        assert!(unmoved_journal_baseline_intact(&data,&duplicate,"SIG").is_err());
        let exact=vec![a,b];
        assert!(unmoved_journal_baseline_intact(&data,&exact,"OTHER").is_err());
    }

    #[test]
    fn unmoved_baseline_refuses_malformed_journals(){
        let current=vec![item("C:\\Users\\u\\Desktop\\a.txt","a.txt",10,20)];
        let mut wrong_format=unacked_journal();
        wrong_format["format"]=json!(2);
        assert!(unmoved_journal_baseline_intact(&wrong_format,&current,"SIG").is_err());
        let mut empty=unacked_journal();
        empty["original_icons"]=json!([]);
        assert!(unmoved_journal_baseline_intact(&empty,&current,"SIG").is_err());
        let mut bad_row=unacked_journal();
        bad_row["original_icons"]=json!([{"path":"C:\\Users\\u\\Desktop\\a.txt","x":10,"y":20}]);
        assert!(unmoved_journal_baseline_intact(&bad_row,&current,"SIG").is_err());
        let mut duplicate=unacked_journal();
        duplicate["original_icons"]=json!([
            {"path":"C:\\Users\\u\\Desktop\\a.txt","label":"a.txt","x":10,"y":20},
            {"path":"c:\\users\\u\\desktop\\A.TXT","label":"a.txt","x":10,"y":20},
        ]);
        assert!(unmoved_journal_baseline_intact(&duplicate,&current,"SIG").is_err());
    }

    #[test]
    fn archive_stale_recovery_journal_preserves_bytes_and_clears_active_path(){
        let dir=std::env::temp_dir().join(format!(
            "desktopcraft-archive-journal-test-{}",std::process::id()));
        let _=std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let journal=dir.join("native-inbox-recovery.json");
        assert!(archive_stale_recovery_journal(&journal).is_err());
        let payload=b"{\"format\":1,\"original_snap_to_grid\":true}";
        std::fs::write(&journal,payload).unwrap();
        let archived=archive_stale_recovery_journal(&journal).unwrap();
        assert!(!journal.exists());
        assert!(archived.exists());
        assert!(archived.file_name().unwrap().to_string_lossy().starts_with("native-inbox-recovery.archived-"));
        assert_eq!(std::fs::read(&archived).unwrap(),payload);
        let _=std::fs::remove_dir_all(&dir);
    }
}

