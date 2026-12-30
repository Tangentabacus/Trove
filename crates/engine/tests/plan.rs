//! Cases that random runs found, each made small.

use std::collections::HashMap;
use trove_core::{
    hash::{Content, Hash},
    proto::{Kind, Op},
};
use trove_engine::{
    client::Saved,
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
        let remote = Remote {
            id: "b".into(),
            parent: None,
            name: "B".into(),
            kind: Kind::File,
            content: Some(hash(content)),
            mtime: 0,
            deleted,
        };
        st.st.remote.insert("b".into(), remote);
        let d =
            scan(&fs, &st, &Marks::everything(), &Options { settle_ms: 0, ..Options::new(10_000) }).unwrap();
        // While the entry stands, removing the shell would delete it for everyone.
        let stands = !deleted && content == "old";
        assert_eq!(d.stale.is_empty(), stands, "{deleted} {content}: {:?}", d.issues);
        assert_eq!(d.issues.is_empty(), !stands);
        assert!(d.is_clean());
    }
}
