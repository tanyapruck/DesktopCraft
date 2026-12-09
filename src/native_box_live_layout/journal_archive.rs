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

/// An interrupted session leaves hidden Box icons parked together on one
/// point (owner decision 0001). Plan moves for the icons stacked on one exact
/// point onto free Desktop grid cells nearest to that point; every other icon,
/// including one left outside the connected monitors, keeps its position
/// (Explorer owns where icons go when a monitor disappears). In each stack the
/// icon with the first path stays put. The Desktop grid is verified from
/// single loose icons only (not Box icons, not the park point); when they do
/// not verify it, Explorer's default grid on the main work area is used.
pub(super) fn plan_interrupted_unstack(
    items:&[ViewItem],monitors:&[host::Monitor],main_cell:(i32,i32),
    box_paths:&BTreeSet<String>,park:Option<(i32,i32)>,
)->Result<Vec<(String,(i32,i32))>,String>{
    let mut sorted=items.iter().collect::<Vec<_>>();
    sorted.sort_by_key(|item| item.path.to_lowercase());
    let mut taken=BTreeSet::new();
    let (mut kept,mut displaced)=(Vec::new(),Vec::new());
    for item in sorted{
        if taken.insert(item.pos) { kept.push(item); } else { displaced.push(item); }
    }
    if displaced.is_empty(){
        return Ok(Vec::new());
    }
    let main=monitors.iter().find(|m| m.primary).or_else(|| monitors.first())
        .ok_or("No connected monitors")?;
    let stacked=|pos:(i32,i32)| items.iter().filter(|item| item.pos==pos).count()>1;
    let grid_positions=kept.iter()
        .filter(|item| !stacked(item.pos) && park!=Some(item.pos)
            && !box_paths.contains(&item.path.to_lowercase()))
        .map(|item| item.pos).collect::<Vec<_>>();
    let origin=grid_origin_for_screen(monitor_rect(main),&grid_positions,main_cell)
        .unwrap_or_else(|_| {
            let area=if main.work[2]>0 && main.work[3]>0 { main.work } else { main.rect };
            (area[0]+11,area[1]+2)
        });
    let mut occupied=kept.iter()
        .map(|item| (item.pos,cell_for_point(item.pos,main_cell,monitors)))
        .collect::<Vec<_>>();
    let mut moves=Vec::with_capacity(displaced.len());
    for item in displaced{
        let (at,cell)=find_clear_desktop_cell_across_monitors(
            item.pos,origin,main_cell,monitors,&occupied,&[])?;
        occupied.push((at,cell));
        moves.push((item.path.clone(),at));
    }
    Ok(moves)
}

/// Recovery for a checkpoint that cannot be verified (for example one
/// recorded on another monitor layout): spread out only the stacked icons
/// instead of Auto-arranging the whole Desktop, restore the recorded
/// Align-to-Grid preference and archive the checkpoint. The caller must
/// already have confirmed that no Explorer native callback mapping is
/// attached, and falls back to Auto arrange when this refuses.
pub fn unstack_interrupted_desktop(
    view:&DesktopView,
    journal:&std::path::Path,
)->Result<PathBuf,String>{
    if view.icons_visible()!=Some(true){
        return Err("Explorer desktop icons are not visible".into());
    }
    let data:Value=std::fs::read(journal).ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("Recovery journal unreadable")?;
    if data["format"]!=1 {
        return Err("Recovery journal format unsupported".into());
    }
    let box_paths=data["allowed_box_paths"].as_array().into_iter().flatten()
        .filter_map(|p| p.as_str()).map(str::to_lowercase).collect::<BTreeSet<_>>();
    let park=data["hidden_park_point"]["x"].as_i64().zip(data["hidden_park_point"]["y"].as_i64())
        .and_then(|(x,y)| Some((i32::try_from(x).ok()?,i32::try_from(y).ok()?)));
    let cell=view.spacing().ok_or("Explorer icon spacing unavailable")?;
    let monitors=host::monitors();
    let moves=plan_interrupted_unstack(&view.items(),&monitors,cell,&box_paths,park)?;
    if !moves.is_empty() && view.position(&moves)!=moves.len(){
        return Err("Explorer refused to move stacked desktop icons".into());
    }
    // Explorer re-snaps icons on a monitor with another DPI about a second
    // later; check the settled result, again after Align-to-Grid returns.
    let still_stacked=|| {
        std::thread::sleep(Duration::from_millis(1200));
        let after=view.items();
        let off_target=moves.iter().filter(|(path,at)| !after.iter()
            .any(|i| i.path.eq_ignore_ascii_case(path) && i.pos==*at)).count();
        let stacked=!plan_interrupted_unstack(&after,&monitors,cell,&box_paths,park)
            .is_ok_and(|left| left.is_empty());
        (stacked,off_target)
    };
    if !moves.is_empty() && still_stacked().0 {
        return Err("Desktop icons are still stacked after the move".into());
    }
    if let Some(original)=data["original_snap_to_grid"].as_bool(){
        if view.snap_to_grid()!=Some(original) && !view.set_snap_to_grid(original){
            return Err("Explorer refused to restore Align icons to grid".into());
        }
    }
    let (stacked,off_target)=still_stacked();
    if stacked {
        return Err("Desktop icons are stacked again after restoring Align icons to grid".into());
    }
    let archived=archive_stale_recovery_journal(journal)?;
    host::event("INFO","native_desktop.interrupted_unstacked",&format!(
        "{} stacked icons moved to free Desktop cells ({off_target} settled off their planned cell); checkpoint archived at {}",
        moves.len(),archived.display()));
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

    fn monitor(key:&str,x:i32,y:i32,dpi:u32,primary:bool)->host::Monitor{
        host::Monitor{key:key.into(),rect:[x,y,2560,1440],work:[x,y,2560,1380],dpi,primary}
    }

    fn apply(items:&[ViewItem],moves:&[(String,(i32,i32))])->Vec<ViewItem>{
        let mut after=items.to_vec();
        for (path,at) in moves{
            after.iter_mut().find(|i| &i.path==path).unwrap().pos=*at;
        }
        after
    }

    #[test]
    fn unstack_moves_only_parked_icons_to_free_cells(){
        let monitors=[monitor("main",0,0,96,true)];
        let cell=(75,107);
        let none=BTreeSet::new();
        let items=vec![
            item("C:\\d\\a.lnk","a",11,2),
            item("C:\\d\\b.lnk","b",86,2),
            // Three hidden icons parked on one point, the first one stays.
            item("C:\\d\\p1.lnk","p1",2411,1216),
            item("C:\\d\\p2.lnk","p2",2411,1216),
            item("C:\\d\\p3.lnk","p3",2411,1216),
            // Left on a monitor that is gone: Explorer's call, not ours.
            item("C:\\d\\z.lnk","z",3000,300),
        ];
        let moves=plan_interrupted_unstack(&items,&monitors,cell,&none,Some((2411,1216))).unwrap();
        let moved=moves.iter().map(|(p,_)| p.as_str()).collect::<Vec<_>>();
        assert_eq!(moved,["C:\\d\\p2.lnk","C:\\d\\p3.lnk"]);
        let mut targets=moves.iter().map(|(_,at)| *at).collect::<Vec<_>>();
        for &at in &targets{
            assert_eq!(((at.0-11).rem_euclid(75),(at.1-2).rem_euclid(107)),(0,0),"on the Desktop grid");
            assert!(monitor_rect(&monitors[0]).contains(at));
            assert!(![(11,2),(86,2),(2411,1216)].contains(&at));
        }
        targets.sort();
        targets.dedup();
        assert_eq!(targets.len(),2,"every moved icon gets its own cell");
        let after=apply(&items,&moves);
        assert_eq!(plan_interrupted_unstack(&after,&monitors,cell,&none,None),Ok(vec![]));
    }

    #[test]
    fn unstack_ignores_box_and_park_icons_for_the_grid_and_falls_back_to_the_default_grid(){
        let monitors=[monitor("main",0,0,96,true)];
        let cell=(75,107);
        // Box icons sit on a Box grid that is not the Desktop grid.
        let boxes=["c:\\d\\x.lnk","c:\\d\\y.lnk"].map(String::from).into_iter().collect::<BTreeSet<_>>();
        let items=vec![
            item("C:\\d\\a.lnk","a",161,216),
            item("C:\\d\\x.lnk","x",1003,507),
            item("C:\\d\\y.lnk","y",1078,507),
            item("C:\\d\\p1.lnk","p1",2411,1216),
            item("C:\\d\\p2.lnk","p2",2411,1216),
        ];
        let moves=plan_interrupted_unstack(&items,&monitors,cell,&boxes,Some((2411,1216))).unwrap();
        assert_eq!(moves.len(),1);
        let at=moves[0].1;
        assert_eq!(((at.0-11).rem_euclid(75),(at.1-2).rem_euclid(107)),(0,0));
        // No single loose icon verifies a grid: Explorer's default grid on the work area.
        let only_stack=vec![item("C:\\d\\p1.lnk","p1",500,500),item("C:\\d\\p2.lnk","p2",500,500)];
        let moves=plan_interrupted_unstack(&only_stack,&monitors,cell,&BTreeSet::new(),Some((500,500))).unwrap();
        let at=moves[0].1;
        assert_eq!(((at.0-11).rem_euclid(75),(at.1-2).rem_euclid(107)),(0,0));
    }

    #[test]
    fn unstack_on_a_125_percent_monitor_uses_its_scaled_grid(){
        let monitors=[monitor("main",0,0,96,true),monitor("side",2560,-1,120,false)];
        let cell=(75,107);
        let none=BTreeSet::new();
        let items=vec![
            item("C:\\d\\a.lnk","a",11,2),
            item("C:\\d\\b.lnk","b",86,109),
            item("C:\\d\\p1.lnk","p1",4800,1200),
            item("C:\\d\\p2.lnk","p2",4800,1200),
        ];
        let moves=plan_interrupted_unstack(&items,&monitors,cell,&none,Some((4800,1200))).unwrap();
        assert_eq!(moves.len(),1);
        let at=moves[0].1;
        assert!(monitor_rect(&monitors[1]).contains(at),"stays on the monitor it was parked on");
        // 125%: cells 94×134 from the scaled main offset (11,2)->(14,2) on that monitor.
        assert_eq!(((at.0-2574).rem_euclid(94),(at.1-1).rem_euclid(134)),(0,0));
        assert_eq!(plan_interrupted_unstack(&apply(&items,&moves),&monitors,cell,&none,None),Ok(vec![]));
    }

    #[test]
    fn unstack_leaves_a_tidy_desktop_alone(){
        let monitors=[monitor("main",0,0,96,true)];
        let tidy=vec![item("C:\\d\\a.lnk","a",11,2),item("C:\\d\\b.lnk","b",86,2),
            item("C:\\d\\z.lnk","z",3000,300)];
        assert_eq!(plan_interrupted_unstack(&tidy,&monitors,(75,107),&BTreeSet::new(),None),Ok(vec![]));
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

