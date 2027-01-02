//! An archive is a backup of the old definitions, not a queue.
use super::*;

#[test]
fn orphaned_archive_never_reenables_or_replays_retired_plans() {
    let source = test_dir();
    let paths = [
        legacy_record(&source, "deleted"),
        legacy_record(&source, "disabled"),
    ];
    let claims = claim_due_automations(&source, at(12, 15)).unwrap();
    assert_eq!(claims.len(), 2);
    for job in claims {
        assert!(begin_attempt(&source, &job).unwrap());
        finish_attempt(&source, &job, AttemptOutcome::Completed, at(12, 15)).unwrap();
    }
    delete_automation(&source, "deleted").unwrap();
    save_automation(&source, automation("disabled", 15, false), at(12, 16)).unwrap();
    assert_eq!(scan_due(&source, at(12, 31), 4).unwrap(), 0);

    for (empty_db, mixed) in [(false, false), (true, false), (false, true)] {
        let dir = test_dir();
        let archive = dir.join("legacy-v1");
        fs::create_dir(&archive).unwrap();
        for path in &paths {
            let name = path.file_name().unwrap();
            fs::copy(source.join("legacy-v1").join(name), archive.join(name)).unwrap();
        }
        if empty_db {
            fs::File::create(dir.join("automations.sqlite3")).unwrap();
        }
        let root = mixed.then(|| legacy_record(&dir, "other"));
        // Opening SQLite can itself create an empty file. Every path must
        // still refuse the next attempt, not just the first startup.
        assert!(recover_interrupted(&dir).is_err());
        assert!(list_for_editor(&dir).is_err());
        assert!(scan_due(&dir, at(12, 31), 4).is_err());
        assert!(admit_next(&dir, || at(12, 31)).is_err());
        if let Some(path) = root {
            assert!(path.exists());
        }
        for path in &paths {
            let name = path.file_name().unwrap();
            assert_eq!(
                fs::read(source.join("legacy-v1").join(name)).unwrap(),
                fs::read(archive.join(name)).unwrap()
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }
    fs::remove_dir_all(source).unwrap();
}

fn stage(dir: &Path) -> Vec<EditorRecord> {
    let mut db = Connection::open(dir.join("automations.sqlite3")).unwrap();
    assert_eq!(migrate_step(&mut db, dir).unwrap(), ARCHIVING_V3);
    collect_records(&db, |record, revision, _| {
        Some(EditorRecord {
            record,
            revision: revision.to_owned(),
        })
    })
    .unwrap()
}

#[test]
fn interrupted_archive_resumes_only_the_staged_set_even_with_two_openers() {
    for moved in 0..=2 {
        let dir = test_dir();
        let files = [legacy_record(&dir, "a"), legacy_record(&dir, "b")];
        let bytes = files.each_ref().map(|f| fs::read(f).unwrap());
        let staged = stage(&dir);
        let archive = dir.join("legacy-v1");
        for f in files.iter().take(moved) {
            fs::rename(f, archive.join(f.file_name().unwrap())).unwrap();
        }
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    barrier.wait();
                    let loaded = list_for_editor(&dir).unwrap();
                    assert_eq!(loaded.len(), 2);
                    for (a, b) in loaded.iter().zip(&staged) {
                        assert_eq!(a.record, b.record);
                        assert_eq!(a.revision, b.revision);
                    }
                });
            }
        });
        for (f, original) in files.iter().zip(bytes) {
            assert!(!f.exists());
            assert_eq!(
                fs::read(archive.join(f.file_name().unwrap())).unwrap(),
                original
            );
        }
        assert_eq!(claim_due_automations(&dir, at(12, 15)).unwrap().len(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn changed_or_incomplete_staging_cannot_activate_or_move_other_plans() {
    let dir = test_dir();
    let a = legacy_record(&dir, "a");
    let b = legacy_record(&dir, "b");
    let staged = stage(&dir);
    let archived = dir.join("legacy-v1").join(b.file_name().unwrap());
    let saved = dir.join("saved");
    fs::rename(&b, &saved).unwrap();
    assert!(scan_due(&dir, at(12, 15), 4).is_err());
    assert!(a.exists());

    let mut changed = staged[1].record.clone();
    changed.automation.workflow_id = "other".to_owned();
    fs::write(&archived, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(recover_interrupted(&dir).is_err());
    assert!(list_for_editor(&dir).is_err());
    assert!(a.exists());

    fs::copy(&saved, &archived).unwrap();
    fs::copy(&saved, &b).unwrap();
    assert!(scan_due(&dir, at(12, 15), 4).is_err());
    assert!(a.exists());
    fs::remove_file(&b).unwrap();
    assert_eq!(list_automations(&dir).unwrap().len(), 2);
    fs::remove_dir_all(dir).unwrap();
}
