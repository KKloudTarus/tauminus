// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

fn posix(text: &str) -> Result<HostPath, PathError> {
    HostPath::parse(OsFamily::Posix, text)
}

fn win(text: &str) -> Result<HostPath, PathError> {
    HostPath::parse(OsFamily::Windows, text)
}

fn text(result: Result<HostPath, PathError>) -> String {
    result.unwrap().as_str().to_owned()
}

#[test]
fn windows_ignores_case_and_separator_style() {
    assert_eq!(win("C:/Work").unwrap(), win(r"c:\work").unwrap());
    assert_eq!(win(r"C:\Work\").unwrap(), win("c:/WORK").unwrap());
    // The spelling the user wrote is kept, apart from the drive letter.
    assert_eq!(text(win("c:/Work/App")), r"C:\Work\App");
}

#[test]
fn linux_is_case_sensitive() {
    assert_ne!(posix("/srv/App").unwrap(), posix("/srv/app").unwrap());
    assert_eq!(posix("/srv/App").unwrap(), posix("/srv//App/").unwrap());
}

#[test]
fn posix_paths_resolve_dots_lexically() {
    assert_eq!(text(posix("/")), "/");
    assert_eq!(text(posix("///")), "/");
    assert_eq!(text(posix("/a/./b/../c/")), "/a/c");
    assert_eq!(text(posix("/a/b/../../..")), "/");
    assert_eq!(text(posix("/../..")), "/");
    assert_eq!(text(posix("/a/.../b")), "/a/.../b");
    assert_eq!(text(posix(r"/a\b")), r"/a\b");
    assert_eq!(text(posix("/ spaced name /x")), "/ spaced name /x");
}

#[test]
fn windows_paths_resolve_dots_and_roots() {
    assert_eq!(text(win("C:/")), r"C:\");
    assert_eq!(text(win(r"c:\")), r"C:\");
    assert_eq!(text(win(r"C:\a\..\..\b")), r"C:\b");
    assert_eq!(text(win(r"C:\a\.\b\\c")), r"C:\a\b\c");
    assert_eq!(text(win(r"\\srv\share")), r"\\srv\share");
    assert_eq!(text(win("//srv/share/x/../y/")), r"\\srv\share\y");
    // `..` cannot climb out of the share.
    assert_eq!(text(win(r"\\srv\share\..\..")), r"\\srv\share");
    assert_eq!(
        win(r"\\SRV\Share\a").unwrap(),
        win(r"\\srv\share\A").unwrap()
    );
}

#[test]
fn a_path_is_absolute() {
    for bad in ["src", "./src", "../x", "~", "~/work", " /a"] {
        assert_eq!(posix(bad), Err(PathError::NotAbsolute), "{bad}");
    }
    for bad in [
        "work", r"C:work", "C:", r"\work", r"\\srv", r"\\srv\", "~", "1:\\x",
    ] {
        assert_eq!(win(bad), Err(PathError::NotAbsolute), "{bad}");
    }
}

#[test]
fn windows_refuses_reserved_characters_and_device_paths() {
    for bad in [
        r"C:\a<b",
        r"C:\a|b",
        r"C:\a?",
        r"C:\a*",
        "C:\\a\"b",
        r"C:\file.txt:stream",
        r"\\?\C:\x",
        r"\\.\pipe\x",
    ] {
        assert!(matches!(win(bad), Err(PathError::Name(_))), "{bad}");
    }
    // These are fine on a POSIX host.
    assert!(posix("/a<b|c?d*e:f").is_ok());
}

#[test]
fn empty_control_and_long_paths_are_refused() {
    assert_eq!(posix(""), Err(PathError::Empty));
    for bad in ["/a\0b", "/a\nb", "/a\tb", "/a\u{7f}", "/a\u{85}"] {
        assert_eq!(posix(bad), Err(PathError::Control), "{bad:?}");
        assert_eq!(win(&format!("C:{bad}")), Err(PathError::Control), "{bad:?}");
    }
    let name = "a".repeat(MAX_PATH - 1);
    assert!(posix(&format!("/{name}")).is_ok());
    assert_eq!(posix(&format!("/{name}b")), Err(PathError::TooLong));
    // The limit counts bytes, not characters.
    let wide = "é".repeat(MAX_PATH / 2);
    assert_eq!(posix(&format!("/{wide}")), Err(PathError::TooLong));
    // A long input whose normal form is short is still refused: the
    // limit protects the parser too.
    let dots = "/.".repeat(MAX_PATH);
    assert_eq!(posix(&dots), Err(PathError::TooLong));
}

#[test]
fn within_compares_directory_boundaries() {
    let root = posix("/srv/app").unwrap();
    assert!(posix("/srv/app").unwrap().within(&root));
    assert!(posix("/srv/app/src/x").unwrap().within(&root));
    assert!(!posix("/srv/app2").unwrap().within(&root));
    assert!(!posix("/srv").unwrap().within(&root));
    assert!(!posix("/srv/App/x").unwrap().within(&root));
    assert!(posix("/srv/app").unwrap().within(&posix("/").unwrap()));
    let root = win(r"C:\Work").unwrap();
    assert!(win("c:/work/App").unwrap().within(&root));
    assert!(!win(r"C:\Work2").unwrap().within(&root));
    assert!(win(r"C:\Work").unwrap().within(&win(r"C:\").unwrap()));
    assert!(!win(r"D:\Work").unwrap().within(&win(r"C:\").unwrap()));
    // Families never nest in each other.
    assert!(!posix("/a").unwrap().within(&win(r"C:\").unwrap()));
}

#[test]
fn a_path_has_a_last_name_unless_it_is_a_root() {
    assert_eq!(posix("/srv/app/").unwrap().file_name(), Some("app"));
    assert_eq!(posix("/").unwrap().file_name(), None);
    assert_eq!(win(r"C:\Work\App").unwrap().file_name(), Some("App"));
    assert_eq!(win(r"C:\").unwrap().file_name(), None);
    assert_eq!(win(r"\\srv\share").unwrap().file_name(), None);
    assert_eq!(win(r"\\srv\share\x").unwrap().file_name(), Some("x"));
    assert_eq!(default_name(&posix("/").unwrap()), "/");
    assert_eq!(default_name(&win(r"C:\").unwrap()), r"C:\");
    assert_eq!(default_name(&posix("/srv/app").unwrap()), "app");
    let long = format!("/{}", "n".repeat(300));
    assert_eq!(default_name(&posix(&long).unwrap()).chars().count(), 128);
}

fn pid(id: &str) -> ProjectId {
    ProjectId::parse(id).unwrap()
}

fn saved(id: &str) -> HostRef {
    HostRef::Saved(HostId::parse(id).unwrap())
}

fn add(list: &mut ProjectList, id: &str, host: &HostRef, path: &str) -> Result<(), ProjectError> {
    list.add(
        pid(id),
        host.clone(),
        posix(path).unwrap(),
        Label::parse(id).unwrap(),
        ProjectOrigin::Manual,
    )
}

fn order(list: &ProjectList, host: &HostRef) -> Vec<(String, u32)> {
    list.on_host(host)
        .map(|p| (p.id.to_string(), p.order))
        .collect()
}

#[test]
fn the_same_folder_twice_on_a_host_is_refused_with_the_existing_name() {
    let mut list = ProjectList::default();
    let host = saved("web");
    add(&mut list, "api", &host, "/srv/api").unwrap();
    let again = add(&mut list, "api2", &host, "/srv//api/");
    assert_eq!(
        again,
        Err(ProjectError::Duplicate {
            name: "api".to_owned()
        })
    );
    assert_eq!(again.unwrap_err().field(), Some("path"));
    assert_eq!(list.len(), 1);
}

#[test]
fn the_same_folder_on_two_hosts_is_two_projects() {
    let mut list = ProjectList::default();
    add(&mut list, "a", &saved("one"), "/srv/api").unwrap();
    add(&mut list, "b", &saved("two"), "/srv/api").unwrap();
    add(&mut list, "c", &HostRef::Local, "/srv/api").unwrap();
    assert_eq!(list.len(), 3);
}

#[test]
fn the_list_keeps_hosts_together_and_order_dense() {
    let mut list = ProjectList::default();
    let (one, two) = (saved("one"), saved("two"));
    add(&mut list, "a", &one, "/a").unwrap();
    add(&mut list, "x", &two, "/x").unwrap();
    add(&mut list, "b", &one, "/b").unwrap();
    add(&mut list, "l", &HostRef::Local, "/l").unwrap();
    add(&mut list, "c", &one, "/c").unwrap();
    assert_eq!(
        order(&list, &one),
        [("a".into(), 0), ("b".into(), 1), ("c".into(), 2)]
    );
    assert_eq!(order(&list, &two), [("x".into(), 0)]);
    // Local sorts before saved hosts, and each host is one block.
    let ids: Vec<_> = list.iter().map(|p| p.id.to_string()).collect();
    assert_eq!(ids, ["l", "a", "b", "c", "x"]);
    list.remove(&pid("b")).unwrap();
    assert_eq!(order(&list, &one), [("a".into(), 0), ("c".into(), 1)]);
}

#[test]
fn reorder_moves_within_one_host_only() {
    let mut list = ProjectList::default();
    let (one, two) = (saved("one"), saved("two"));
    for (id, host) in [("a", &one), ("b", &one), ("c", &one), ("d", &one)] {
        add(&mut list, id, host, &format!("/{id}")).unwrap();
    }
    add(&mut list, "x", &two, "/x").unwrap();
    add(&mut list, "y", &two, "/y").unwrap();
    list.move_to(&pid("a"), 2).unwrap();
    assert_eq!(
        order(&list, &one),
        [
            ("b".into(), 0),
            ("c".into(), 1),
            ("a".into(), 2),
            ("d".into(), 3)
        ]
    );
    list.move_to(&pid("d"), 0).unwrap();
    assert_eq!(
        order(&list, &one),
        [
            ("d".into(), 0),
            ("b".into(), 1),
            ("c".into(), 2),
            ("a".into(), 3)
        ]
    );
    list.move_to(&pid("c"), 2).unwrap();
    assert_eq!(order(&list, &two), [("x".into(), 0), ("y".into(), 1)]);
    // Past the host's last place is refused, not clamped into another host.
    assert_eq!(
        list.move_to(&pid("x"), 2),
        Err(ProjectError::Position {
            position: 2,
            len: 2
        })
    );
    assert!(matches!(
        list.move_to(&pid("nope"), 0),
        Err(ProjectError::NoSuch(_))
    ));
}

#[test]
fn the_home_project_is_never_stored_or_changed() {
    let mut list = ProjectList::default();
    assert_eq!(
        add(&mut list, HOME_ID, &HostRef::Local, "/home/me"),
        Err(ProjectError::ReservedId("home".into()))
    );
    let home = ProjectId::home();
    assert!(home.is_home());
    assert_eq!(list.remove(&home).unwrap_err(), ProjectError::Home);
    assert_eq!(list.move_to(&home, 0).unwrap_err(), ProjectError::Home);
    assert_eq!(
        list.rename(&home, Label::parse("x").unwrap()).unwrap_err(),
        ProjectError::Home
    );
    assert_eq!(
        list.set_path(&home, posix("/x").unwrap()).unwrap_err(),
        ProjectError::Home
    );
}

#[test]
fn changing_a_path_checks_the_others_on_the_host() {
    let mut list = ProjectList::default();
    let one = saved("one");
    add(&mut list, "a", &one, "/a").unwrap();
    add(&mut list, "b", &one, "/b").unwrap();
    add(&mut list, "c", &saved("two"), "/c").unwrap();
    assert_eq!(
        list.set_path(&pid("a"), posix("/b/").unwrap()),
        Err(ProjectError::Duplicate { name: "b".into() })
    );
    // Its own folder again, and a folder another host uses, are fine.
    list.set_path(&pid("a"), posix("/a").unwrap()).unwrap();
    list.set_path(&pid("a"), posix("/c").unwrap()).unwrap();
    assert_eq!(list.get(&pid("a")).unwrap().path.as_str(), "/c");
}

#[test]
fn limits_are_2000_in_all_and_512_per_host() {
    let mut list = ProjectList::default();
    let host = saved("big");
    for i in 0..MAX_PROJECTS_PER_HOST {
        add(&mut list, &format!("p{i}"), &host, &format!("/p{i}")).unwrap();
    }
    assert_eq!(
        add(&mut list, "extra", &host, "/extra"),
        Err(ProjectError::TooManyOnHost)
    );
    for h in 0..3 {
        let host = saved(&format!("h{h}"));
        for i in 0..MAX_PROJECTS_PER_HOST {
            if list.len() == MAX_PROJECTS - 1 {
                break;
            }
            add(&mut list, &format!("h{h}p{i}"), &host, &format!("/p{i}")).unwrap();
        }
    }
    let host = saved("last");
    add(&mut list, "last1", &host, "/x").unwrap();
    assert_eq!(list.len(), MAX_PROJECTS);
    assert_eq!(
        add(&mut list, "last2", &host, "/y"),
        Err(ProjectError::TooMany)
    );
}

fn project(id: &str, host: &HostRef, path: &str, order: u32) -> Project {
    Project {
        id: pid(id),
        host: host.clone(),
        path: posix(path).unwrap(),
        name: Label::parse(id).unwrap(),
        origin: ProjectOrigin::Manual,
        order,
    }
}

#[test]
fn new_repairs_order_and_checks_ids_and_limits() {
    let one = saved("one");
    let list = ProjectList::new(vec![
        project("c", &one, "/c", 9),
        project("a", &one, "/a", 3),
        project("b", &one, "/b", 3),
    ])
    .unwrap();
    assert_eq!(
        order(&list, &one),
        [("a".into(), 0), ("b".into(), 1), ("c".into(), 2)]
    );
    assert_eq!(
        ProjectList::new(vec![
            project("a", &one, "/a", 0),
            project("a", &one, "/b", 1)
        ]),
        Err(ProjectError::DuplicateId(pid("a")))
    );
    assert!(matches!(
        ProjectList::new(vec![project("home", &HostRef::Local, "/h", 0)]),
        Err(ProjectError::ReservedId(_))
    ));
    // The same folder twice on a host loads: two devices may have added it.
    assert_eq!(
        ProjectList::new(vec![
            project("a", &one, "/a", 0),
            project("b", &one, "/a", 1)
        ])
        .unwrap()
        .len(),
        2
    );
    let many: Vec<_> = (0..=MAX_PROJECTS_PER_HOST)
        .map(|i| project(&format!("p{i}"), &one, &format!("/p{i}"), 0))
        .collect();
    assert_eq!(ProjectList::new(many), Err(ProjectError::TooManyOnHost));
    let all: Vec<_> = (0..=MAX_PROJECTS)
        .map(|i| project(&format!("p{i}"), &saved(&format!("h{}", i / 100)), "/p", 0))
        .collect();
    assert_eq!(ProjectList::new(all), Err(ProjectError::TooMany));
}

#[test]
fn ids_and_spaces_are_checked() {
    assert!(ProjectId::parse("a-b_C9").is_ok());
    for bad in ["", "a b", "a/b", &"x".repeat(65)] {
        assert!(matches!(ProjectId::parse(bad), Err(ProjectError::Id(_))));
    }
    assert!(ProjectOrigin::herdr("work").is_ok());
    assert_eq!(ProjectOrigin::herdr(""), Err(ProjectError::Space));
    assert_eq!(ProjectOrigin::herdr("a\nb"), Err(ProjectError::Space));
}
