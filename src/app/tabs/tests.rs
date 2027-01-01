use super::*;
use crate::lsp;
use std::fs;

fn fixture() -> Result<(tempfile::TempDir, Repo)> {
    let dir = tempfile::tempdir()?;
    let repo = Repo::from_root(dir.path().to_owned());
    repo.run(&["init", "-q"])?;
    repo.run(&["config", "user.name", "Test"])?;
    repo.run(&["config", "user.email", "test@example.org"])?;
    Ok((dir, repo))
}

fn commit(repo: &Repo) -> Result<String> {
    repo.run(&["add", "-A"])?;
    repo.run(&[
        "-c",
        "core.hooksPath=/dev/null",
        "commit",
        "--no-gpg-sign",
        "-qm",
        "test",
    ])?;
    repo.resolve("HEAD", "commit")
}

fn lookup(app: &mut App, side: usize, path: &str, line: usize, column: usize) -> Result<()> {
    let root = app.repo.root.clone();
    let item = lsp::Location {
        path: root.join(path),
        line,
        column,
        end: None,
    };
    let p = Peek::new(Request::Lookup(Lookup::References), side, vec![item], root);
    app.modal = Some(Modal::Peek(Box::new(p)));
    app.key(Char('o').into())?;
    Ok(())
}

#[test]
fn both_lookup_sides_reuse_renamed_tab_and_history_restores_unicode() -> Result<()> {
    let (_dir, repo) = fixture()?;
    let common = "same line of code\n".repeat(10);
    fs::write(repo.root.join("old.rs"), format!("𐐀old\n{common}"))?;
    fs::write(repo.root.join("caller.rs"), "before\n")?;
    fs::write(repo.root.join("same.rs"), &common)?;
    let a = commit(&repo)?;
    fs::rename(repo.root.join("old.rs"), repo.root.join("new.rs"))?;
    fs::write(repo.root.join("new.rs"), format!("extra\n𐐀new\n{common}"))?;
    fs::write(repo.root.join("caller.rs"), "after\n")?;
    let b = commit(&repo)?;
    let mut app = App::new(
        repo,
        Mode::Between(a, b),
        true,
        Some(false),
        Default::default(),
    )?;
    app.open_path("caller.rs")?;
    app.focus = Focus::Old;
    app.review.docs[0].set(0, 3);
    lookup(&mut app, 0, "old.rs", 0, 2)?;
    assert_eq!(app.loaded_path(), Some("new.rs"));
    assert_eq!(app.focus, Focus::Old);
    assert_eq!(app.review.docs[0].cursor_line(), "𐐀old");
    assert_eq!(app.review.docs[0].col, 1);
    app.key(KeyEvent::new(Left, Mod::ALT))?;
    assert_eq!(
        (app.loaded_path(), app.focus, app.review.docs[0].col),
        (Some("caller.rs"), Focus::Old, 3)
    );
    app.focus = Focus::New;
    lookup(&mut app, 1, "new.rs", 1, 3)?;
    assert_eq!(app.focus, Focus::New);
    assert_eq!(app.review.docs[1].cursor_line(), "𐐀new");
    assert_eq!(app.review.docs[1].col, 2);
    assert_eq!(app.tabs().len(), 2);
    assert!(app.traverse(true).is_err());
    lookup(&mut app, 0, "same.rs", 5, 2)?;
    assert_eq!(app.focus, Focus::Old);
    assert_eq!(app.review.docs[1].row, 5);
    assert!(app.review.rows.is_empty());
    app.close_current()?;
    app.traverse(false)?;
    assert_eq!(app.loaded_path(), Some("new.rs"));
    lookup(&mut app, 1, "same.rs", 4, 1)?;
    app.traverse(false)?;
    app.traverse(true)?;
    assert_eq!(
        (app.loaded_path(), app.focus, app.review.docs[1].row),
        (Some("same.rs"), Focus::New, 4)
    );
    assert!(lookup(&mut app, 1, "missing.rs", 0, 0).is_err());
    assert!(matches!(app.modal, Some(Modal::Peek(_))));
    assert_eq!(app.loaded_path(), Some("same.rs"));
    Ok(())
}

#[test]
fn comparison_groups_keep_independent_search_and_closed_comment_locations() -> Result<()> {
    let (_dir, repo) = fixture()?;
    let path = repo.root.join("app.rs");
    fs::write(&path, "first\nnext\n")?;
    let a = commit(&repo)?;
    fs::write(&path, "second\nnext\n")?;
    let b = commit(&repo)?;
    fs::write(&path, "third\nnext\n")?;
    let c = commit(&repo)?;
    let ab = Mode::Between(a.clone(), b.clone());
    let bc = Mode::Between(b, c.clone());
    let ac = Mode::Between(a, c);
    let mut app = App::new(repo, ab.clone(), true, Some(false), Default::default())?;
    app.key(Enter.into())?;
    app.focus = Focus::Old;
    app.search = "first".into();
    app.review.docs[0].set(0, 2);
    app.key(Char('a').into())?;
    app.paste("remember");
    app.key(Enter.into())?;
    for mode in [bc.clone(), ac] {
        app.refresh(mode, None)?;
        assert!(app.tabs().is_empty());
        app.key(Enter.into())?;
        assert_eq!(app.review.docs[1].cursor_line(), "third");
        assert!(app.search.is_empty());
    }
    // The open-files picker filters as soon as you type and lists the
    // comparison left most recently first.
    app.key(KeyEvent::new(Char('e'), Mod::CONTROL))?;
    for c in "app".chars() {
        app.key(Char(c).into())?;
    }
    app.key(Down.into())?;
    app.key(Down.into())?;
    app.key(Enter.into())?;
    assert_eq!(app.mode, ab);
    assert_eq!(
        (app.focus, app.search.as_str(), app.review.docs[0].col),
        (Focus::Old, "first", 2)
    );
    app.key(KeyEvent::new(Char('w'), Mod::CONTROL))?;
    app.refresh(bc.clone(), None)?;
    app.key(Char('C').into())?;
    app.key(Enter.into())?;
    assert_eq!((app.mode.clone(), app.focus), (ab, Focus::Old));
    assert_eq!(app.review.docs[0].cursor_line(), "first");
    assert!(app.comments.dirty);
    app.traverse(false)?;
    assert_eq!(app.mode, bc);
    Ok(())
}

#[test]
fn previews_closing_and_narrow_layout_do_not_lose_tab_state() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for d in ["one", "two", "three"] {
        fs::create_dir(repo.root.join(d))?;
        fs::write(repo.root.join(d).join("lib.rs"), "first\nsecond\n")?;
    }
    let mut app = App::new(repo, Mode::Working, false, Some(false), Default::default())?;
    for path in ["one/lib.rs", "two/lib.rs", "three/lib.rs"] {
        app.open_path(path)?;
    }
    app.review.docs[1].set(1, 3);
    app.search = "second".into();
    app.key(Esc.into())?;
    app.key(Down.into())?;
    app.key(Char('{').into())?;
    assert!(!app.preview_pending());
    assert_eq!(app.loaded_path(), Some("two/lib.rs"));
    app.key(Char('}').into())?;
    assert_eq!(
        (
            app.review.docs[1].row,
            app.review.docs[1].col,
            app.search.as_str()
        ),
        (1, 3, "second")
    );
    for (width, height) in [(42, 11), (120, 32)] {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))?;
        let frame = term.draw(|f| crate::ui::draw(f, &app))?;
        let text: String = frame.buffer.content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("three/lib.rs") && text.contains("3/3"));
    }
    app.close_current()?;
    assert_eq!(app.loaded_path(), Some("two/lib.rs"));
    app.close_current()?;
    app.close_current()?;
    assert!(app.tabs().is_empty());
    assert_eq!(app.focus, Focus::Files);
    Ok(())
}

#[test]
fn diff_lookup_uses_its_source_side_and_expanded_peek_opens_at_the_cursor() -> Result<()> {
    let (_dir, repo) = fixture()?;
    let path = repo.root.join("source.rs");
    fs::write(&path, "context\nbefore\n")?;
    fs::write(repo.root.join("target.rs"), "first\nsecond\n")?;
    commit(&repo)?;
    fs::write(path, "context\nafter\n")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.key(Enter.into())?;
    for (text, expected) in [("-before", 0), ("+after", 1), (" context", 1)] {
        let row = app
            .review
            .patch
            .text
            .lines()
            .position(|line| line == text)
            .unwrap();
        app.focus = Focus::Diff;
        app.review.goto_patch(row, 1);
        assert_eq!(app.focus_source()?, expected);
    }
    let root = app.repo.root.clone();
    let location = lsp::Location {
        path: root.join("target.rs"),
        line: 0,
        column: 0,
        end: None,
    };
    let peek = Peek::new(Request::Lookup(Lookup::Definition), 0, vec![location], root);
    app.modal = Some(Modal::Peek(Box::new(peek)));
    for key in [Enter, Down, Right, Char('o')] {
        app.key(key.into())?;
    }
    assert_eq!(app.focus, Focus::Old);
    assert_eq!(app.loaded_path(), Some("target.rs"));
    assert_eq!((app.review.docs[0].row, app.review.docs[0].col), (1, 1));
    app.key(Char('a').into())?;
    app.paste("unchanged file");
    app.key(Enter.into())?;
    assert_eq!(app.comments.items[0].file, "target.rs");
    app.close_current()?;
    app.key(Char('C').into())?;
    app.key(Enter.into())?;
    assert_eq!(app.loaded_path(), Some("target.rs"));
    assert_eq!(app.review.docs[0].cursor_line(), "second");
    Ok(())
}

#[test]
fn comment_on_a_deleted_file_reports_the_missing_side() -> Result<()> {
    let (_dir, repo) = fixture()?;
    let path = repo.root.join("gone.rs");
    fs::write(&path, "first\n")?;
    commit(&repo)?;
    fs::write(&path, "second\n")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.key(Enter.into())?;
    app.focus = Focus::New;
    app.key(Char('a').into())?;
    app.paste("note");
    app.key(Enter.into())?;
    assert_eq!(app.comments.items[0].side, Focus::New);
    fs::remove_file(&path)?;
    app.refresh(Mode::Working, None)?;
    app.key(Char('C').into())?;
    app.key(Enter.into())?;
    assert_eq!(
        app.notice,
        "Commented side no longer available · comment retained"
    );
    assert_eq!(app.loaded_path(), Some("gone.rs"));
    assert_eq!(app.comments.items.len(), 1);
    Ok(())
}

#[test]
fn open_any_file_in_clean_comparison_and_manage_groups() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), name)?;
    }
    commit(&repo)?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    assert!(app.files.is_empty());
    let ctrl = |c| KeyEvent::new(Char(c), Mod::CONTROL);
    for name in ["a", "b"] {
        app.key(ctrl('p'))?;
        app.paste(name);
        app.key(Enter.into())?;
        assert_eq!(app.loaded_path(), Some(name));
    }
    app.key(Char('2').into())?;
    app.key(ctrl('e'))?;
    app.key(ctrl('t'))?;
    assert_eq!(app.mode, Mode::Staged);
    assert_eq!(app.loaded_path(), Some("a"));
    app.key(ctrl('e'))?;
    app.key(Down.into())?;
    app.key(ctrl('k'))?;
    app.key(Esc.into())?;
    app.key(Char('1').into())?;
    assert_eq!(app.tabs().len(), 1);
    assert_eq!(app.loaded_path(), Some("a"));
    // Back to the Staged tab across the comparison switch.
    app.key(ctrl('o'))?;
    assert_eq!(
        (app.mode.clone(), app.loaded_path()),
        (Mode::Staged, Some("a"))
    );
    app.key(Char('1').into())?;
    app.key(ctrl('e'))?;
    app.key(ctrl('x'))?;
    app.key(ctrl('w'))?;
    assert!(app.tabs().is_empty() && app.suspended.is_empty() && app.modal.is_none());
    Ok(())
}

#[test]
fn history_resolves_current_status_and_skips_or_clamps_stale_locations() -> Result<()> {
    let (_dir, repo) = fixture()?;
    let lines: String = (1..=10).map(|n| format!("{n}\n")).collect();
    fs::write(repo.root.join("a"), &lines)?;
    fs::write(repo.root.join("d"), "keep\n")?;
    fs::write(repo.root.join("b"), "x\n")?;
    commit(&repo)?;
    fs::write(repo.root.join("a"), lines.replace("10", "ten"))?;
    fs::remove_file(repo.root.join("d"))?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;

    // A remembered deleted file that is back on disk opens as it is now.
    app.open_path("d")?;
    app.focus = Focus::Old;
    lookup(&mut app, 0, "b", 0, 0)?;
    app.close_current()?;
    app.repo.run(&["checkout", "--", "d"])?;
    app.refresh(Mode::Working, None)?;
    app.traverse(false)?;
    assert_eq!(app.current_file().map(|f| f.status), Some('='));
    assert!(app.review.docs.iter().all(|d| d.present));

    // A line that no longer exists clamps to the end of the file.
    app.open_path("a")?;
    app.focus = Focus::New;
    app.review.docs[1].set(8, 0);
    lookup(&mut app, 1, "b", 0, 0)?;
    fs::write(app.repo.root.join("a"), "short\n")?;
    app.refresh(Mode::Working, None)?;
    app.traverse(false)?;
    assert_eq!(
        (app.loaded_path(), app.focus, app.review.docs[1].row),
        (Some("a"), Focus::New, 0)
    );

    // A location in a file that cannot open any more is dropped, not retried.
    let outside = tempfile::tempdir()?;
    let external = outside.path().join("lib.rs");
    fs::write(&external, "fn f() {}\n")?;
    lookup(&mut app, 1, external.to_str().unwrap(), 0, 0)?;
    assert_eq!(app.current_file().and_then(File::external_side), Some(1));
    lookup(&mut app, 1, "b", 0, 0)?;
    fs::remove_file(&external)?;
    assert!(app.traverse(false).is_err());
    app.traverse(false)?;
    assert_eq!(app.loaded_path(), Some("a"));
    Ok(())
}

#[test]
fn list_preview_of_an_open_file_shows_its_tab_and_enter_returns_to_it() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "one\ntwo\n")?;
    }
    fs::write(repo.root.join("same"), "one\ntwo\n")?;
    commit(&repo)?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "one\nchanged\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_file(0)?;
    app.review.docs[1].set(1, 2);
    app.open_file(1)?;
    app.key(Esc.into())?;
    app.key(Up.into())?;
    app.load();
    assert_eq!((app.active_tab(), app.focus), (Some(0), Focus::Files));
    assert_eq!((app.review.docs[1].row, app.review.docs[1].col), (1, 2));
    app.key(Enter.into())?;
    assert_eq!((app.loaded_path(), app.focus), (Some("a"), Focus::New));

    // An unchanged file is not in the list; Enter still returns to it.
    app.open_path("same")?;
    app.review.docs[0].set(1, 0);
    app.focus = Focus::Old;
    app.key(Esc.into())?;
    app.key(Enter.into())?;
    assert_eq!(
        (app.loaded_path(), app.focus, app.review.docs[0].row),
        (Some("same"), Focus::Old, 1)
    );
    Ok(())
}

#[test]
fn session_fold_reset_reaches_parked_tabs_and_keeps_their_cursors_visible() -> Result<()> {
    let (_dir, repo) = fixture()?;
    let old = (1..=20).map(|n| format!("line {n}\n")).collect::<String>();
    fs::write(repo.root.join("a"), &old)?;
    fs::write(repo.root.join("b"), "before\n")?;
    commit(&repo)?;
    fs::write(
        repo.root.join("a"),
        old.replace("line 1\n", "first\n")
            .replace("line 20\n", "last\n"),
    )?;
    fs::write(repo.root.join("b"), "after\n")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_file(0)?;
    app.key(Char('z').into())?;
    app.key(Char('Z').into())?;
    app.open_file(1)?;
    app.key(Char('{').into())?;
    // Ordinary tab switches preserve the expanded region on lines 5–16.
    for _ in 0..4 {
        app.key(Down.into())?;
    }
    assert_eq!(app.review.docs[1].cursor_line(), "line 5");
    let reset_from_other_tab = |app: &mut App| -> Result<()> {
        for key in ['}', 'z', 'z', '{'] {
            app.key(Char(key).into())?;
        }
        Ok(())
    };
    reset_from_other_tab(&mut app)?;
    app.key(Down.into())?;
    assert_eq!(app.review.docs[1].cursor_line(), "line 6");
    app.key(Char('g').into())?;
    reset_from_other_tab(&mut app)?;
    for _ in 0..4 {
        app.key(Down.into())?;
    }
    for doc in &app.review.docs {
        assert_eq!(doc.cursor_line(), "line 17");
    }
    Ok(())
}

#[test]
fn switching_tabs_keeps_unchanged_reviews_and_records_navigation() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    commit(&repo)?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_path("a")?;
    let text = app.review.docs[1].text.clone();
    app.open_path("b")?;
    app.key(Char('{').into())?;
    // Same content: the review and its syntax colours are reused.
    assert!(std::sync::Arc::ptr_eq(&app.review.docs[1].text, &text));
    fs::write(app.repo.root.join("a"), "two\n")?;
    app.key(Char('}').into())?;
    app.key(Char('{').into())?;
    assert_eq!(app.review.docs[1].cursor_line(), "two");
    // Open file and tab switches are both navigation.
    app.key(KeyEvent::new(Char('o'), Mod::CONTROL))?;
    assert_eq!(app.loaded_path(), Some("b"));
    app.key(KeyEvent::new(Char('o'), Mod::CONTROL))?;
    assert_eq!(app.loaded_path(), Some("a"));
    Ok(())
}
#[test]
fn repeated_staging_from_a_preview_stays_on_its_file() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    commit(&repo)?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "two\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.key(Tab.into())?;
    assert_eq!((app.active_tab(), app.loaded_path()), (None, Some("a")));
    app.key(Char(' ').into())?;
    assert_eq!(app.loaded_path(), Some("a"));
    assert!(app.key(Char(' ').into()).is_err());
    let staged = app.repo.files(&Mode::Staged)?;
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].path, "a");
    // A preview that vanishes on refresh hands its pane's keys to nobody.
    app.close_current()?;
    app.focus = Focus::New;
    assert_eq!((app.active_tab(), app.loaded_path()), (None, Some("b")));
    fs::write(app.repo.root.join("b"), "one\n")?;
    fs::write(app.repo.root.join("c"), "new\n")?;
    app.key(Char('r').into())?;
    assert_eq!(app.loaded_path(), Some("c"));
    assert_eq!(app.focus, Focus::Files);
    Ok(())
}

#[test]
fn losing_the_last_side_never_changes_the_next_file_on_repeat() -> Result<()> {
    for mode in [Mode::Working, Mode::Staged] {
        let (_dir, repo) = fixture()?;
        if mode == Mode::Working {
            fs::write(repo.root.join("a"), "one\n")?;
        }
        fs::write(repo.root.join("b"), "one\n")?;
        commit(&repo)?;
        fs::write(repo.root.join("b"), "two\n")?;
        if mode == Mode::Working {
            fs::remove_file(repo.root.join("a"))?;
        } else {
            fs::write(repo.root.join("a"), "new\n")?;
            repo.run(&["add", "a", "b"])?;
        }
        let before = repo.run(&["show", ":b"])?;
        let mut app = App::new(repo, mode, true, Some(false), Default::default())?;
        assert_eq!(app.loaded_path(), Some("a"));
        app.focus = Focus::Diff;
        app.key(Char(' ').into())?;
        assert_eq!(app.files[app.index].path, "b");
        for _ in 0..2 {
            assert!(app.key(Char(' ').into()).is_err());
            assert_eq!(app.repo.run(&["show", ":b"])?, before);
        }
        app.key(Esc.into())?;
        app.key(Enter.into())?;
        assert_eq!((app.loaded_path(), app.focus), (Some("b"), Focus::New));
        app.key(Esc.into())?;
        app.key(Char(' ').into())?;
        assert_ne!(app.repo.run(&["show", ":b"])?, before);
    }
    Ok(())
}

#[test]
fn interrupting_a_dialog_never_loses_typed_text() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("a"), "one\n")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    let interrupt = KeyEvent::new(Char('c'), Mod::CONTROL);
    app.open_path("a")?;
    // An empty editor has nothing to lose.
    app.key(Char('a').into())?;
    assert!(app.key(interrupt)?);
    app.paste("draft");
    for uncopied in [false, true] {
        app.comments.dirty = uncopied;
        assert!(!app.key(interrupt)?);
        // Editing continues after a discard warning, even with uncopied comments.
        app.key(Char('C').into())?;
        assert!(matches!(
            &app.modal,
            Some(Modal::Comments(comments::Panel::Edit { input, .. })) if input.text == "draftC"
        ));
        app.key(Backspace.into())?;
    }
    // Discarding a draft and losing uncopied comments each require confirmation.
    assert!(!app.key(interrupt)?);
    assert!(!app.key(interrupt)?);
    assert!(app.confirming_quit);
    assert!(app.key(interrupt)?);
    app.key(Esc.into())?;
    app.key(Enter.into())?;
    assert_eq!(app.comments.items[0].text, "draft");
    // Cancelling the uncopied-comments prompt returns to the commit editor.
    app.modal = Some(Modal::Commit(Input::default()));
    app.paste("message");
    assert!(!app.key(interrupt)?);
    assert!(!app.key(interrupt)?);
    assert!(app.confirming_quit);
    app.key(Esc.into())?;
    assert!(matches!(&app.modal, Some(Modal::Commit(input)) if input.text == "message"));
    Ok(())
}

#[test]
fn whole_file_staging_from_the_list_keeps_the_list_focused() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    commit(&repo)?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "two\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_file(0)?;
    app.key(Esc.into())?;
    for _ in 0..2 {
        app.key(Char(' ').into())?;
        assert_eq!(app.focus, Focus::Files);
    }
    assert!(app.files.is_empty());
    assert_eq!(app.repo.files(&Mode::Staged)?.len(), 2);
    Ok(())
}

#[test]
fn ignored_dependency_results_open_read_only() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join(".gitignore"), "node_modules/\n")?;
    fs::write(repo.root.join("app.ts"), "use();\n")?;
    commit(&repo)?;
    fs::create_dir_all(repo.root.join("node_modules/lib"))?;
    fs::write(
        repo.root.join("node_modules/lib/index.d.ts"),
        "declare function use(): void;\n",
    )?;
    fs::write(repo.root.join("app.ts"), "use();\nuse();\n")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_path("app.ts")?;
    app.focus = Focus::New;
    lookup(&mut app, 1, "node_modules/lib/index.d.ts", 0, 17)?;
    assert_eq!(app.current_file().and_then(File::external_side), Some(1));
    assert_eq!(
        app.review.docs[1].cursor_line(),
        "declare function use(): void;"
    );
    // The lookup reader names it the same way, a tracked file by its path.
    let root = app.repo.root.clone();
    let ignored = root.join("node_modules/lib/index.d.ts");
    assert_eq!(
        app.document_path(1, &root, &ignored)?,
        ignored.to_str().unwrap()
    );
    assert_eq!(app.document_path(1, &root, &root.join("app.ts"))?, "app.ts");
    Ok(())
}

#[test]
fn opening_from_a_preview_starts_from_the_left_tab_and_drops_forward_history() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b", "c"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    commit(&repo)?;
    for name in ["a", "b", "c"] {
        fs::write(repo.root.join(name), "two\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_file(0)?;
    app.open_path("b")?;
    app.traverse(false)?;
    assert_eq!(app.loaded_path(), Some("a"));
    // Preview c from the list, then open it: a is where that navigation started.
    app.key(Esc.into())?;
    app.index = 2;
    app.load();
    assert_eq!(app.active_tab(), None);
    app.key(Enter.into())?;
    assert_eq!(app.loaded_path(), Some("c"));
    assert!(app.traverse(true).is_err(), "forward to b was dropped");
    app.traverse(false)?;
    assert_eq!(app.loaded_path(), Some("a"));
    Ok(())
}

#[test]
fn a_file_that_cannot_open_stays_selected_for_whole_file_staging() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("a"), "text\n")?;
    fs::write(repo.root.join("b"), b"\0binary")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.key(Char('/').into())?;
    app.paste("b");
    assert!(
        app.key(Enter.into()).is_err(),
        "binary files can't be shown"
    );
    app.key(Char(' ').into())?;
    assert_eq!(app.repo.run(&["ls-files"])?, "b\n");
    Ok(())
}

#[test]
fn entries_sharing_a_path_open_and_refresh_as_themselves() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("a"), "old\n")?;
    let base = commit(&repo)?;
    repo.run(&["rm", "--cached", "-q", "a"])?;
    fs::write(repo.root.join("a"), "new\n")?;
    let mode = Mode::Base(base);
    let mut app = App::new(repo, mode.clone(), true, Some(false), Default::default())?;
    let added = app.files.iter().position(|f| f.status == '?').unwrap();
    app.index = added;
    app.load();
    app.refresh(mode.clone(), None)?;
    assert_eq!(app.files[app.index].status, '?');
    assert_eq!(app.review.docs[1].line(0), "new");
    app.open_file(added)?;
    assert_eq!((app.focus, app.review.docs[1].line(0)), (Focus::New, "new"));
    app.refresh(mode, None)?;
    assert_eq!(app.current_file().map(|f| f.status), Some('?'));
    let deleted = app.files.iter().position(|f| f.status == 'D').unwrap();
    app.open_file(deleted)?;
    assert_eq!((app.tabs().len(), app.focus), (2, Focus::Old));
    Ok(())
}

#[test]
fn enter_opens_what_the_list_highlights_after_staging_the_left_file() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    commit(&repo)?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "two\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_file(0)?;
    app.key(Esc.into())?;
    app.key(Char(' ').into())?;
    app.key(Enter.into())?;
    assert_eq!(app.loaded_path(), Some("b"));
    Ok(())
}

#[test]
fn source_comments_follow_their_side_across_a_reused_name() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("old"), "original\n")?;
    fs::write(repo.root.join("other"), "x\n")?;
    let base = commit(&repo)?;
    fs::write(repo.root.join("other"), "y\n")?;
    let mode = Mode::Base(base);
    let mut app = App::new(repo, mode.clone(), true, Some(false), Default::default())?;
    app.open_path("old")?;
    app.focus = Focus::Old;
    app.key(Char('a').into())?;
    app.paste("keep");
    app.key(Enter.into())?;
    app.repo.run(&["mv", "old", "new"])?;
    fs::write(app.repo.root.join("old"), "unrelated\n")?;
    app.refresh(mode, None)?;
    app.key(Char('C').into())?;
    app.key(Enter.into())?;
    assert_eq!(
        (
            app.loaded_path(),
            app.focus,
            app.review.docs[0].cursor_line()
        ),
        (Some("new"), Focus::Old, "original")
    );
    assert!(app.notice.is_empty(), "{}", app.notice);
    Ok(())
}

#[test]
fn back_to_a_deleted_side_shows_the_surviving_one() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    commit(&repo)?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_path("a")?;
    app.focus = Focus::New;
    app.open_path("b")?;
    fs::remove_file(app.repo.root.join("a"))?;
    app.refresh(Mode::Working, None)?;
    app.key(KeyEvent::new(Char('o'), Mod::CONTROL))?;
    assert_eq!((app.loaded_path(), app.focus), (Some("a"), Focus::Old));
    Ok(())
}

#[test]
fn returning_to_a_tab_through_the_list_is_recorded() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    commit(&repo)?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "two\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    for key in [Enter, Esc, Down, Enter] {
        app.key(key.into())?;
    }
    for key in [
        Enter.into(),
        Tab.into(),
        KeyEvent::new(BackTab, Mod::SHIFT),
        KeyEvent::new(Char('b'), Mod::SUPER),
    ] {
        app.key(Esc.into())?;
        app.key(Up.into())?;
        app.key(key)?;
        assert_eq!(app.loaded_path(), Some("a"));
        assert_ne!(app.focus, Focus::Files);
        app.key(KeyEvent::new(Char('o'), Mod::CONTROL))?;
        assert_eq!(app.loaded_path(), Some("b"), "{key:?}");
    }
    Ok(())
}

#[test]
fn browsing_past_open_tabs_keeps_the_original_navigation_point() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b", "c", "d"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    for i in 0..3 {
        app.open_file(i)?;
    }
    app.traverse(false)?;
    app.key(Esc.into())?;
    for key in [Up, Down] {
        app.key(key.into())?;
        app.flush_load();
    }
    app.key(Enter.into())?;
    assert_eq!(app.loaded_path(), Some("b"));
    app.traverse(true)?;
    assert_eq!(app.loaded_path(), Some("c"));
    app.key(Esc.into())?;
    app.key(Up.into())?;
    app.flush_load();
    app.open_path("d")?;
    app.traverse(false)?;
    assert_eq!(app.loaded_path(), Some("c"));
    Ok(())
}

#[test]
fn searching_or_matching_brackets_enters_the_previewed_tab_in_history() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(repo.root.join(name), "(pair)\nnext\n")?;
    }
    for search in [true, false] {
        let mut app = App::new(
            Repo::from_root(repo.root.clone()),
            Mode::Working,
            true,
            Some(false),
            Default::default(),
        )?;
        app.open_file(1)?;
        app.open_file(0)?;
        app.key(Esc.into())?;
        app.key(Down.into())?;
        if search {
            app.key(KeyEvent::new(Char('f'), Mod::CONTROL))?;
            app.paste("pair");
            app.key(Enter.into())?;
        } else {
            app.key(Char('%').into())?;
        }
        app.key(Down.into())?;
        app.open_path("c.txt")?;
        app.traverse(false)?;
        assert_eq!(
            (app.loaded_path(), app.review.docs[1].row),
            (Some("b.txt"), 1)
        );
        app.traverse(false)?;
        assert_eq!(app.loaded_path(), Some("a.txt"));
    }
    Ok(())
}

#[test]
fn back_from_a_preview_keeps_forward_history_after_reentering_the_tab() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b", "c"] {
        fs::write(repo.root.join(name), "one\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_file(0)?;
    app.open_file(1)?;
    app.key(Esc.into())?;
    app.index = 2;
    app.load();
    app.traverse(false)?;
    assert_eq!(app.loaded_path(), Some("a"));
    app.key(Esc.into())?;
    app.key(Enter.into())?;
    app.traverse(true)?;
    assert_eq!(app.loaded_path(), Some("b"));
    Ok(())
}

#[test]
fn snapshot_lookup_after_deletion_opens_the_repository_path() -> Result<()> {
    for mode in [Mode::Working, Mode::Staged] {
        let (_dir, repo) = fixture()?;
        fs::write(repo.root.join("b.rs"), "fn b() {}\n")?;
        commit(&repo)?;
        let [previous, _] = crate::workspace::Workspace::pair(&repo, &mode);
        let root = previous.prepare()?;
        let mut app = App::new(repo, mode.clone(), true, Some(false), Default::default())?;
        if mode == Mode::Working {
            fs::remove_file(app.repo.root.join("b.rs"))?;
        } else {
            app.repo.run(&["rm", "--cached", "b.rs"])?;
        }
        app.open_location(0, &root, &root.join("b.rs"), 0, 3)?;
        drop(previous);
        app.refresh(mode, None)?;
        assert_eq!((app.loaded_path(), app.focus), (Some("b.rs"), Focus::Old));
        assert_eq!(app.review.docs[0].cursor_line(), "fn b() {}");
    }
    Ok(())
}

#[test]
fn lookup_opens_a_new_worktree_file_as_the_same_tab_as_the_picker() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("a"), "one\n")?;
    commit(&repo)?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    fs::write(app.repo.root.join("new"), "fresh\n")?;
    lookup(&mut app, 1, "new", 0, 0)?;
    assert_eq!(app.current_file().unwrap().status, '?');
    assert_eq!(app.loaded_path(), Some("new"));
    app.open_path("new")?;
    assert_eq!(app.tabs().len(), 1);
    Ok(())
}

#[test]
fn open_file_sees_files_created_since_the_last_scan() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("a"), "one\n")?;
    commit(&repo)?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    fs::write(app.repo.root.join("new"), "fresh\n")?;
    app.key(KeyEvent::new(Char('p'), Mod::CONTROL))?;
    app.paste("new");
    app.key(Enter.into())?;
    assert_eq!(app.current_file().map(|f| f.status), Some('?'));
    assert_eq!(app.review.docs[1].line(0), "fresh");
    Ok(())
}

#[test]
fn closing_filtered_tabs_keeps_the_exact_filter() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["foo.rs", "foo bar", "foo baz"] {
        fs::write(repo.root.join(name), "x\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    for name in ["foo.rs", "foo bar", "foo baz"] {
        app.open_path(name)?;
    }
    app.key(KeyEvent::new(Char('e'), Mod::CONTROL))?;
    for c in "foo ".chars() {
        app.key(Char(c).into())?;
    }
    for _ in 0..2 {
        app.key(KeyEvent::new(Char('w'), Mod::CONTROL))?;
    }
    let left: Vec<_> = app.tabs().iter().map(|t| t.file.path.as_str()).collect();
    assert_eq!(left, ["foo.rs"]);
    Ok(())
}

#[test]
fn open_files_picker_waits_for_a_pending_preview() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "x\n")?;
    }
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_file(0)?;
    app.open_file(1)?;
    app.key(Esc.into())?;
    app.key(Up.into())?;
    assert!(app.preview_pending());
    app.key(KeyEvent::new(Char('e'), Mod::CONTROL))?;
    assert_eq!(app.active_tab(), Some(0));
    let Some(Modal::Pick(p)) = &app.modal else {
        panic!("open files")
    };
    let (label, _) = &p.items[p.selected];
    assert!(label.starts_with('*') && label.ends_with(" a"), "{label}");
    Ok(())
}

#[test]
fn a_failed_open_selects_that_file_for_space_wherever_it_started() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("a"), "old\n")?;
    commit(&repo)?;
    fs::write(repo.root.join("a"), "new\n")?;
    fs::write(repo.root.join("b"), b"\0binary")?;
    for start_in_source in [true, false] {
        let mut app = App::new(
            Repo::from_root(repo.root.clone()),
            Mode::Working,
            true,
            Some(false),
            Default::default(),
        )?;
        let picker = if start_in_source {
            app.open_path("a")?;
            Char('/')
        } else {
            Char('p')
        };
        let mods = if start_in_source {
            Mod::NONE
        } else {
            Mod::CONTROL
        };
        app.key(KeyEvent::new(picker, mods))?;
        app.paste("b");
        assert!(
            app.key(Enter.into()).is_err(),
            "binary files can't be shown"
        );
        assert_eq!(app.focus, Focus::Files);
        app.key(Char(' ').into())?;
        assert_eq!(app.repo.run(&["diff", "--cached", "--name-only"])?, "b\n");
        app.repo.run(&["reset", "-q"])?;
    }
    Ok(())
}

#[test]
fn a_moved_head_restarts_staged_servers_even_with_the_index_untouched() -> Result<()> {
    let (_dir, repo) = fixture()?;
    for (name, text) in [("a", "1\n"), ("b", "1\n")] {
        fs::write(repo.root.join(name), text)?;
    }
    commit(&repo)?;
    fs::write(repo.root.join("a"), "2\n")?;
    commit(&repo)?;
    for name in ["a", "b"] {
        fs::write(repo.root.join(name), "3\n")?;
    }
    repo.run(&["add", "-A"])?;
    let mut app = App::new(repo, Mode::Staged, true, Some(false), Default::default())?;
    app.open_file(0)?;
    let before = app.semantic.workspace_ids().unwrap();
    let head = app.repo.resolve("HEAD", "commit")?;
    // Not a staging: only HEAD moves.
    app.repo.run(&["update-ref", "HEAD", "HEAD^"])?;
    app.open_file(1)?;
    let after = app.semantic.workspace_ids().unwrap();
    assert!(before[0] != after[0] && before[1] != after[1]);

    // Suspended servers of a HEAD that moved since they started aren't resumed.
    app.semantic.warm(0, "a.rs");
    let parked = app.semantic.workspace_ids().unwrap();
    app.refresh(Mode::Working, None)?;
    app.repo.run(&["update-ref", "HEAD", &head])?;
    app.refresh(Mode::Staged, None)?;
    assert_ne!(app.semantic.workspace_ids().unwrap(), parked);
    Ok(())
}

#[test]
fn staging_keeps_the_worktree_side_servers_and_refresh_restarts_all() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("a.rs"), "fn a() {}\n")?;
    commit(&repo)?;
    fs::write(repo.root.join("a.rs"), "fn b() {}\n")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.open_path("a.rs")?;
    app.semantic.warm(1, "a.rs");
    let before = app.semantic.workspace_ids().unwrap();
    app.focus = Focus::Diff;
    let row = app
        .review
        .rows
        .iter()
        .position(|r| r.hunk.is_some())
        .unwrap();
    app.review.goto_patch(row, 0);
    app.key(Char(' ').into())?;
    let after = app.semantic.workspace_ids().unwrap();
    assert_ne!(before[0], after[0], "the index side follows the staging");
    assert_eq!(before[1], after[1], "the worktree side stays warm");
    assert_eq!(app.semantic.servers(), 1);
    app.key(Char('r').into())?;
    let refreshed = app.semantic.workspace_ids().unwrap();
    assert!(refreshed[0] != after[0] && refreshed[1] != after[1]);
    Ok(())
}

#[test]
fn warm_servers_stay_within_the_cap_as_comparisons_start_theirs() -> Result<()> {
    let (_dir, repo) = fixture()?;
    fs::write(repo.root.join("a"), "1\n")?;
    commit(&repo)?;
    fs::write(repo.root.join("a"), "2\n")?;
    repo.run(&["add", "a"])?;
    fs::write(repo.root.join("a"), "3\n")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    let warm = |app: &mut App| {
        for side in 0..2 {
            for path in ["a.rs", "b.py"] {
                app.semantic.warm(side, path);
            }
        }
    };
    warm(&mut app);
    app.refresh(Mode::Staged, None)?;
    assert_eq!(app.servers.len(), 1, "the worktree's servers stay warm");
    warm(&mut app);
    app.tick();
    let suspended: usize = app.servers.iter().map(|s| s.servers.servers()).sum();
    assert!(app.semantic.servers() + suspended <= 6);
    assert_eq!(app.semantic.servers(), 4);
    // Over the cap within one comparison: idle ones go, least recent first.
    warm(&mut app);
    app.tick();
    assert_eq!(app.semantic.servers(), 6);
    Ok(())
}

#[test]
fn stale_hunk_rejected_and_final_stage_keeps_unchanged_tab() -> Result<()> {
    let (_dir, repo) = fixture()?;
    let path = repo.root.join("a");
    fs::write(&path, "first\n")?;
    commit(&repo)?;
    fs::write(&path, "second\n")?;
    let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
    app.key(Enter.into())?;
    fs::write(&path, "third\n")?;
    assert!(app.stage().is_err());
    assert_eq!(app.repo.run(&["show", ":a"])?, "first\n");
    app.stage()?;
    assert_eq!(app.repo.run(&["show", ":a"])?, "third\n");
    assert!(app.files.is_empty());
    assert_eq!(app.loaded_path(), Some("a"));
    assert!(app.review.docs.iter().all(|d| d.present));
    assert!(app.review.rows.is_empty());
    assert!(app.stage().is_err());
    Ok(())
}
