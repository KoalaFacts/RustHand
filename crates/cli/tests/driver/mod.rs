//! Drives the interactive session as a person does: keys go in as a terminal sends them, and what is on the screen is
//! read back.
#![allow(dead_code)] // each test program uses its own part

use rusthand_app::context::resolve;
use rusthand_app::settings::Home;
use rusthand_app::ui::keys::{Input, Parser};
use rusthand_app::ui::repl::{Msg, Repl, Start};
use rusthand_app::ui::screen::Screen;
use rusthand_app::ui::text::{plain_lines, width, Line};
use rusthand_runtime::util::shell_path;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Starting Git and bash takes seconds each on a busy Windows computer.
const LIMIT: Duration = Duration::from_secs(90);

#[derive(Default)]
pub struct Shown {
    pub size: (usize, usize),
    /// The size the session was last told: what it draws has to fit this one, for a test changes `size` at any moment.
    told: (usize, usize),
    frame: String,
    /// What was said to the terminal, and what was left in it at the end.
    said: String,
    left: Option<String>,
}

struct Fake(Arc<Mutex<Shown>>);

impl Screen for Fake {
    fn size(&self) -> (usize, usize) {
        let mut shown = self.0.lock().unwrap();
        shown.told = shown.size;
        shown.told
    }

    fn draw(&mut self, rows: &[Line], cursor: Option<(usize, usize)>) {
        let mut shown = self.0.lock().unwrap();
        let text = plain_lines(rows);
        let (columns, height) = shown.told;
        assert_eq!(rows.len(), height, "{text}");
        assert!(text.lines().all(|line| width(line) <= columns), "{text}");
        assert!(cursor.is_none_or(|(row, _)| row < height));
        shown.frame = text;
    }

    fn forget(&mut self) {}

    fn say(&mut self, sequence: &str) {
        self.0.lock().unwrap().said += sequence;
    }

    fn mouse(&mut self, _: bool) {}

    fn lend(&mut self, work: &mut dyn FnMut()) {
        work();
    }

    fn suspend(&mut self) {}

    fn leave(&mut self, rows: &[Line]) {
        self.0.lock().unwrap().left = Some(plain_lines(rows));
    }
}

pub struct Place {
    pub _dir: TempDir,
    pub home: Home,
    pub work: PathBuf,
}

/// A trusted folder whose sessions go to `url`, which needs no key.
pub fn place(url: &str) -> Place {
    let dir = tempfile::tempdir().unwrap();
    let root = resolve(dir.path());
    let (home, work) = (Home(root.join("home")), root.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home.0).unwrap();
    home.save_setting("api_base", url.into()).unwrap();
    home.save_setting("session_titles", "off".into()).unwrap();
    home.set_trust(&work, true).unwrap();
    Place { home, work, _dir: dir }
}

/// Git is kept from recording the files while `closed` is there; `held` is there once it waits.
pub struct Held {
    pub closed: PathBuf,
    pub held: PathBuf,
}

pub struct Driver {
    pub shown: Arc<Mutex<Shown>>,
    sender: Sender<Msg>,
    thread: Option<JoinHandle<i32>>,
}

impl Place {
    pub fn start(&self) -> Driver {
        self.start_with(Start::default)
    }

    pub fn start_with(&self, start: impl FnOnce() -> Start + Send + 'static) -> Driver {
        let shown = Arc::new(Mutex::new(Shown { size: (140, 60), ..Shown::default() }));
        let (sender, messages) = channel();
        let (home, work, screen, own) = (self.home.clone(), self.work.clone(), shown.clone(), sender.clone());
        let thread = std::thread::spawn(move || {
            Repl::new(&home, &work, Box::new(Fake(screen)), own, messages).run(start()).unwrap()
        });
        Driver { shown, sender, thread: Some(thread) }
    }

    /// From here on git cannot record the files, until `closed` is removed; it goes with the folder when the test fails.
    /// There has to have been a turn. What holds git is slow.txt, which is new: for a file it has recorded before, git
    /// may not run the filter.
    pub fn hold_git(&self) -> Held {
        let (closed, held) = (self.home.0.join("closed"), self.home.0.join("held"));
        std::fs::write(&closed, "").unwrap();
        let store = std::fs::read_dir(self.home.0.join("snapshots")).unwrap().next().unwrap().unwrap().path();
        let (gate, mark) = (shell_path(&closed), shell_path(&held));
        let filter = format!(": > '{mark}'; while test -e '{gate}'; do sleep 0.1; done; cat");
        let mut git = std::process::Command::new("git");
        git.arg(format!("--git-dir={}", store.display())).args(["config", "filter.slow.clean", &filter]);
        assert!(git.status().unwrap().success());
        let attributes = store.join("info").join("attributes");
        let known = std::fs::read_to_string(&attributes).unwrap();
        std::fs::write(&attributes, format!("{known}slow.txt filter=slow\n")).unwrap();
        std::fs::write(self.work.join("slow.txt"), "slow").unwrap();
        Held { closed, held }
    }

    pub fn session(&self) -> PathBuf {
        self.home.all_sessions()[0].path.clone()
    }
}

impl Driver {
    /// Keys as a terminal sends them.
    pub fn send(&self, keys: &str) {
        let mut parser = Parser::default();
        let mut inputs = parser.feed(keys.as_bytes());
        inputs.extend(parser.flush());
        for input in inputs {
            self.input(input);
        }
    }

    pub fn input(&self, input: Input) {
        assert!(self.sender.send(Msg::Input(input)).is_ok(), "the session is over");
    }

    pub fn frame(&self) -> String {
        self.shown.lock().unwrap().frame.clone()
    }

    pub fn until(&self, what: &str, done: impl Fn(&str) -> bool) -> String {
        let start = Instant::now();
        loop {
            let frame = self.frame();
            if done(&frame) {
                return frame;
            }
            let over = self.thread.as_ref().is_some_and(JoinHandle::is_finished);
            assert!(!over && start.elapsed() < LIMIT, "waiting for {what}:\n{frame}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn sees(&self, text: &str) -> String {
        self.until(&format!("{text:?}"), |frame| frame.contains(text))
    }

    /// The text in the input.
    pub fn input_is(&self, text: &str) {
        let text = text.to_string();
        self.until(&format!("the input to be {text:?}"), |frame| typed(frame) == text);
    }

    /// Send a message and wait for the turn to end.
    pub fn turn(&self, text: &str) -> String {
        let ends = |frame: &str| frame.matches(" ╰─ ").count();
        let before = ends(&self.frame());
        self.send(&format!("{text}\r"));
        self.until("the turn to end", |frame| ends(frame) > before && !frame.contains(" ┆"))
    }

    /// Quit, and return what is left in the terminal.
    pub fn quit(&mut self) -> String {
        self.send("\x04");
        self.ended()
    }

    pub fn ended(&mut self) -> String {
        assert_eq!(self.thread.take().unwrap().join().unwrap(), 0);
        self.shown.lock().unwrap().left.clone().unwrap()
    }
}

/// What stands between the two rules.
pub fn typed(frame: &str) -> String {
    let lines: Vec<&str> = frame.lines().collect();
    let rules: Vec<usize> = (0..lines.len()).filter(|i| lines[*i].starts_with("────")).collect();
    let [.., above, below] = rules[..] else { return "no input".into() };
    let inside = lines[above + 1..below].iter().map(|line| line.chars().skip(2).collect::<String>());
    let text = inside.collect::<Vec<_>>().join("\n");
    let empty = text.starts_with("Ask anything ·") || text.starts_with("Write to the model;");
    if empty {
        String::new()
    } else {
        text
    }
}
