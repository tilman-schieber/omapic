mod cli;
mod exif;
mod fsops;
mod history;
mod meta;
mod model;
mod montage;
mod query;
mod quick;
mod shell;
mod theme;
mod thumbs;
mod ui;

use std::path::PathBuf;

use gtk::gio;
use gtk::prelude::*;

const USAGE: &str = "\
omapic — keyboard-driven image viewer and temporary organizer

  omapic               open indexed library (or current directory if it has images)
  omapic -l, --library open the entire indexed library newest-first
  omapic image.jpg     images of that file's directory, image.jpg selected
  omapic DIR           images of DIR
  omapic *.jpg …       exactly the given files

  -r, --recursive      folders include their subfolders (hidden ones excepted)
  --db PATH            read-only SQLite AI index (default: $OMAPIC_DB or
                       ~/.local/share/omapic/index.db)
  --print              on quit, print the paths of the images then shown
                       (one per line, in display order) — for pipelines:
                       omapic --print *.jpg | xargs -d '\\n' cp -t picked/
  --print0             the same, NUL-separated (for xargs -0)

Press ? inside omapic for the keys.";

fn main() -> gtk::glib::ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return gtk::glib::ExitCode::SUCCESS;
    }

    let mut print = None;
    let mut recursive = false;
    let mut library = false;
    let mut db_override: Option<PathBuf> = None;
    let mut args = Vec::new();
    let mut iter = raw.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--print0" => print = Some('\0'),
            "--print" => {
                if print.is_none() {
                    print = Some('\n');
                }
            }
            "-r" | "--recursive" => recursive = true,
            "-l" | "--library" => library = true,
            "--db" => {
                if let Some(p) = iter.next() {
                    db_override = Some(PathBuf::from(p));
                }
            }
            _ if arg.starts_with("--db=") => {
                db_override = Some(PathBuf::from(&arg[5..]));
            }
            _ => args.push(arg),
        }
    }
    let db_path = meta::resolve_db_path(db_override.as_deref());

    // Every invocation is its own throwaway session.
    let application = gtk::Application::builder()
        .application_id("org.omapic.Omapic")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    application.connect_activate(move |application| {
        let input = if library {
            cli::Input { paths: Vec::new(), select: None, dir: None }
        } else {
            cli::resolve(&args, recursive)
        };
        let explicit_files = !library && !args.is_empty() && input.dir.is_none();
        ui::build(application, input, recursive, library, explicit_files, print, db_path.clone());
    });
    application.run_with_args::<&str>(&[])
}
