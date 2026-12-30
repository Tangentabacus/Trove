//! Cases that random runs found, each made small.

use std::collections::HashMap;
use trove_core::{
    hash::{Content, Hash},
    proto::{Kind, Op},
};
use trove_engine::{
    apply::{Get, Source, select},
    client::{Client, Saved},
    fs::{Fs, Stat},
    memfs::MemFs,
    plan::plan,
    scan::{Diff, Marks, Moved, Options, scan},
    state::{Base, Remote, State},
};

fn base(id: &str, parent: Option<&str>, name: &str, content: Option<Hash>) -> Base {
    Base {
        id: id.into(),
        parent: parent.map(String::from),
        name: name.into(),
        kind: if content.is_some() { Kind::File } else { Kind::Dir },
        content,
        stat: Stat::default(),
    }
}

fn hash(s: &str) -> Hash {
    Content::of(s.as_bytes()).hash
}

/// A file takes the name of the directory it was in. The directory can only go once it is empty.
fn file_in_place_of_its_directory(held: Option<&str>) -> Vec<Op> {
    let mut st = Saved::default();
    st.put_base(base("dir", None, "c", None)).unwrap();
    st.put_base(base("file", Some("dir"), "x", Some(hash("1")))).unwrap();
    st.put_base(base("other", Some("dir"), "y", Some(hash("2")))).unwrap();
    let to = |id: &str, name: &str| Moved { id: id.into(), parent: None, name: name.into() };
    let diff =
        Diff { moved: vec![to("file", "c"), to("other", "y")], gone: vec!["dir".into()], ..Diff::default() };
    plan(&st, &diff, |op| Some(op.entry_id().as_str()) == held).unwrap()
}

#[test]
fn a_temporary_name_is_only_given_when_the_real_one_follows() {
    let mut names: HashMap<String, String> = HashMap::new();
    for op in file_in_place_of_its_directory(None) {
        if let Op::Move { entry_id, name, .. } = op {
            names.insert(entry_id, name);
        }
    }
    assert_eq!(names["file"], "c");
    // The other file cannot go yet, so the directory stays, and its name is not free.
    assert_eq!(file_in_place_of_its_directory(Some("other")), vec![]);
}

fn remote(b: &Base) -> Remote {
    Remote {
        id: b.id.clone(),
        parent: b.parent.clone(),
        name: b.name.clone(),
        kind: b.kind,
        content: b.content,
        mtime: 0,
        deleted: false,
    }
}

/// The computer stopped after a file left the disk, and before that was written down. Then the user wants the
/// directory back, or the server has the file again.
#[test]
fn what_was_on_its_way_out_does_not_become_a_deletion() {
    for left_out in [true, false] {
        let mut c = Client::new(MemFs::new(true), Saved::default());
        let (dir, file) = (base("dir", None, "d", None), base("file", Some("dir"), "f", Some(hash("1"))));
        for b in [&dir, &file] {
            c.saved.put_base(b.clone()).unwrap();
            c.saved.st.remote.insert(b.id.clone(), Remote { deleted: !left_out, ..remote(b) });
            c.saved.pending.insert(b.id.clone());
        }
        if left_out {
            c.skip(["dir".to_string()]).unwrap();
        }
        c.restart(2000).unwrap();
        c.skip([]).unwrap();
        c.saved.st.remote.values_mut().for_each(|r| r.deleted = false);
        let opt = Options { settle_ms: 0, ..Options::new(10_000) };
        c.prepare(&Marks::everything(), &opt, 1000, |_, _| false, |_, _, _| true).unwrap();
        assert_eq!(c.outgoing().unwrap().map(|b| b.ops), None, "left out: {left_out}");
    }
}

/// Heard so far: two items with one name. That one of them has another name by now is still to come.
#[test]
fn two_items_never_share_a_name() {
    let fs = MemFs::new(true);
    let mut st = Saved::default();
    for (id, name) in [("1", "b"), ("2", "B")] {
        st.st.remote.insert(id.into(), remote(&base(id, None, name, None)));
    }
    let ids = || ["1".to_string(), "2".to_string()];
    let sel = select(&fs, &st, ids(), |_, _, _| Ok(Get::Missing)).unwrap();
    assert_eq!(sel.actions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["1"]);
}

/// `base` can be behind the disk, after moves that were only partly sent.
#[test]
fn nothing_is_placed_in_a_directory_that_is_not_there() {
    let fs = MemFs::new(true);
    let mut st = Saved::default();
    st.put_base(base("gone", None, "d", None)).unwrap();
    // This one is in a directory that `base` does not know.
    st.put_base(base("orphan", Some("nowhere"), "o", None)).unwrap();
    for b in [
        base("gone", None, "d", None),
        base("orphan", Some("nowhere"), "o", None),
        base("in-gone", Some("gone"), "x", None),
        base("in-orphan", Some("orphan"), "x", None),
        base("free", None, "x", None),
    ] {
        st.st.remote.insert(b.id.clone(), remote(&b));
    }
    let ids = ["in-gone", "in-orphan", "free"].map(String::from);
    let sel = select(&fs, &st, ids, |_, _, _| Ok(Get::Missing)).unwrap();
    assert_eq!(sel.actions.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["free"]);
    assert!(sel.look.dirs.contains(&None), "the place of the missing directory is looked at");
    assert_eq!(sel.forget, ["orphan"], "it arrives again");
}

/// The power goes while another file takes the name of one that leaves, before that is written down or right
/// after. Neither may look like something the user did.
#[test]
fn a_power_cut_during_a_round_is_not_an_edit() {
    for written in [false, true] {
        for identity in [false, true] {
            let mut c = Client::new(MemFs::new(identity), Saved::default());
            c.fs.write("a", b"one", 1000).unwrap();
            let one = Base {
                stat: c.fs.stat("a").unwrap().unwrap().stat,
                ..base("1", None, "a", Some(hash("one")))
            };
            c.saved.put_base(one.clone()).unwrap();
            c.saved.st.remote.insert("1".into(), Remote { deleted: true, ..remote(&one) });
            c.saved.st.remote.insert("2".into(), remote(&base("2", None, "a", Some(hash("two")))));
            c.saved.pending.extend(["1".to_string(), "2".to_string()]);
            let mut saved = c.saved.clone();
            let applied = c
                .apply(
                    2000,
                    |_| false,
                    |fs, w| {
                        fs.write(&w.part, b"two", 0).unwrap();
                        Get::Here(Source::Take(w.part.clone()))
                    },
                )
                .unwrap();
            assert_eq!(applied.old.len(), 1);
            if written {
                saved = c.saved.clone();
            }

            c.saved = saved;
            c.restart(2000).unwrap();
            let opt = Options { settle_ms: 0, ..Options::new(10_000) };
            c.prepare(&Marks::everything(), &opt, 1000, |_, _| false, |_, _, _| true).unwrap();
            let ops = c.outgoing().unwrap().map_or(vec![], |b| b.ops);
            let bad = ops.iter().any(|o| matches!(o, Op::Modify { .. } | Op::Move { .. }));
            assert!(!bad, "written {written}, identity {identity}: {ops:?}");
            assert_eq!(c.fs.tree(), [("a".to_string(), Some(b"two".to_vec()))]);
            assert!(c.fs.names(".trove/staging").unwrap().is_empty());
        }
    }
}

/// The power goes after a deletion was written down, before its old file is gone. The file does not come back
/// into the folder, and as nothing knows its content any more, it is kept.
#[test]
fn a_deleted_file_does_not_come_back_after_a_power_cut() {
    let mut c = Client::new(MemFs::new(true), Saved::default());
    c.fs.write("a", b"one", 1000).unwrap();
    let one = Base { stat: c.fs.stat("a").unwrap().unwrap().stat, ..base("1", None, "a", Some(hash("one"))) };
    c.saved.put_base(one.clone()).unwrap();
    c.saved.st.remote.insert("1".into(), Remote { deleted: true, content: None, ..remote(&one) });
    c.saved.pending.insert("1".to_string());
    let applied = c.apply(2000, |_| false, |_, _| Get::Later).unwrap();
    assert_eq!(applied.old.len(), 1);

    c.restart(3000).unwrap();
    assert!(c.fs.tree().is_empty(), "{:?}", c.fs.tree());
    assert!(c.fs.names(".trove/staging").unwrap().is_empty());
    assert_eq!(c.fs.names(".trove/kept").unwrap(), ["3000-1-file"]);
}

/// A file that is online only, of a content that nobody has any more, under a deleted entry of another content.
#[test]
fn an_empty_shell_of_a_deleted_entry_is_stale() {
    for (deleted, content) in [(true, "old"), (false, "new"), (false, "old")] {
        let fs = MemFs::new(true);
        fs.set_on_demand();
        fs.know(&hash("shell"), b"shell");
        fs.make_online("B", 5, 1000, &hash("shell")).unwrap();
        let mut st = Saved::default();
        st.put_base(base("b", None, "B", Some(hash("old")))).unwrap();
        let b = base("b", None, "B", Some(hash(content)));
        st.st.remote.insert("b".into(), Remote { deleted, ..remote(&b) });
        let d =
            scan(&fs, &st, &Marks::everything(), &Options { settle_ms: 0, ..Options::new(10_000) }).unwrap();
        // While the entry stands, removing the shell would delete it for everyone.
        let stands = !deleted && content == "old";
        assert_eq!(d.stale.is_empty(), stands, "{deleted} {content}: {:?}", d.issues);
        assert_eq!(d.issues.is_empty(), !stands);
        assert!(d.is_clean());
    }
}
