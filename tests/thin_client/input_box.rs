//! The input box besides typing (docs/design/production.md, section 10).

use super::*;

const READY: &str = "Ask anything, or type / for commands";

#[test]
fn an_at_lists_the_files_and_the_model_gets_the_path() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"expect": {"last_user_text": "look at @\"src/my file.rs\" please"}, "events": [{"text": "I did."}]}),
    ]);
    fs::create_dir(sandbox.work.join("src")).unwrap();
    fs::write(sandbox.work.join("src/my file.rs"), "").unwrap();
    let mut tui = sandbox.tui(&[]);
    tui.press("look at @");
    tui.shows("─ Files ─");
    tui.shows("src/");
    tui.press("myf");
    tui.shows("src/my file.rs");
    tui.press("\t");
    tui.shows("look at @\"src/my file.rs\"");
    tui.press("please\r");
    tui.shows("I did.");
    tui.shows(READY);
    tui.quit();
}
