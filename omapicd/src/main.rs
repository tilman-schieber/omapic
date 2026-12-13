mod cluster;
mod db;
mod faces;
mod geo;
mod maps;
mod models;
mod pipeline;
mod rules;
mod siglip;
mod vlm;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::db::{Db, default_db_path};
use crate::models::ModelPaths;
use crate::pipeline::RunOptions;
use crate::vlm::Backend;

#[derive(Parser)]
#[command(name = "omapicd", about = "Background AI tagging & facial recognition daemon for omapic")]
struct Cli {
    /// Override SQLite database path (default: $OMAPIC_DB or ~/.local/share/omapic/index.db)
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Override ONNX models directory (default: ~/.local/share/omapic/models)
    #[arg(long, global = true)]
    models_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Download or manage Stage 1 ONNX models (SCRFD, ArcFace, SigLIP 2)
    Models {
        #[command(subcommand)]
        action: ModelsCmd,
    },
    /// One-shot index of one or more folders (Stage 1 ONNX + Stage 2 Ollama VLM)
    Scan {
        /// Directories or image files to scan
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Stage 1 only (faces + SigLIP tags), skip Ollama VLM captioning
        #[arg(long)]
        fast: bool,
        /// Re-run Stage 2 Ollama VLM captioning & tags even on already-captioned images
        #[arg(long)]
        retag_vlm: bool,
        /// Force CPU execution for ONNX Runtime (disable CUDA)
        #[arg(long)]
        cpu: bool,
        /// Remove index rows for files that no longer exist on disk
        #[arg(long)]
        prune: bool,
        /// VLM model name (ollama default: qwen3-vl:8b-instruct or $OMAPICD_MODEL; claude default: claude-haiku-5-5)
        #[arg(long)]
        model: Option<String>,
        /// Ollama base URL (default: http://127.0.0.1:11434 or $OLLAMA_HOST)
        #[arg(long)]
        ollama_url: Option<String>,
        /// Stage 2 backend: ollama (local) or claude (Anthropic API, needs $ANTHROPIC_API_KEY); default $OMAPICD_BACKEND or ollama
        #[arg(long, value_enum)]
        backend: Option<Backend>,
        /// Parallel Stage 2 requests (default: 1 for ollama, 8 for claude)
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Continuously watch folders with inotify and index new photos in the background
    Watch {
        /// Directories to watch recursively
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Stage 1 only (faces + SigLIP tags), skip Ollama VLM captioning
        #[arg(long)]
        fast: bool,
        /// Force CPU execution for ONNX Runtime (disable CUDA)
        #[arg(long)]
        cpu: bool,
        /// VLM model name (ollama default: qwen3-vl:8b-instruct or $OMAPICD_MODEL; claude default: claude-haiku-5-5)
        #[arg(long)]
        model: Option<String>,
        /// Ollama base URL (default: http://127.0.0.1:11434 or $OLLAMA_HOST)
        #[arg(long)]
        ollama_url: Option<String>,
        /// Stage 2 backend: ollama (local) or claude (Anthropic API, needs $ANTHROPIC_API_KEY); default $OMAPICD_BACKEND or ollama
        #[arg(long, value_enum)]
        backend: Option<Backend>,
    },
    /// Show index statistics (image counts, stages, people, tags, rejections)
    Status,
    /// Extract EXIF GPS coordinates & offline reverse-geocode locations for existing indexed images
    BackfillLocation,
    /// Extract capture timestamps (`taken_at` from EXIF / filename) for existing indexed images
    BackfillDate,
    /// Remove deleted files from the index (specific paths if given, else all missing files)
    Prune {
        paths: Vec<PathBuf>,
    },
    /// Manage recognised people, face clusters, and false-positive rejections
    People {
        #[command(subcommand)]
        action: PeopleCmd,
    },
    /// Offline base map for the omapic map view (Natural Earth, public domain)
    Maps {
        #[command(subcommand)]
        action: MapsCmd,
    },
    /// Rule tags from EXIF camera, folder names and a black & white check (~/.config/omapic/tag-rules.toml)
    Rules {
        #[command(subcommand)]
        action: RulesCmd,
    },
    /// Edit AI captions by hand (edited captions survive `scan --retag-vlm`)
    Caption {
        #[command(subcommand)]
        action: CaptionCmd,
    },
    /// Manage AI tag rejections
    Tags {
        #[command(subcommand)]
        action: TagsCmd,
    },
}

#[derive(Subcommand)]
enum ModelsCmd {
    /// Download SCRFD, ArcFace, and SigLIP 2 ONNX models
    Pull,
}

#[derive(Subcommand)]
enum PeopleCmd {
    /// List named people and unnamed face clusters
    List,
    /// Rename a cluster (e.g. `person_01` -> `alice`) or merge into an existing person
    Rename { old: String, new: String },
    /// Permanently reject a person on the given image paths (flags false positives)
    Reject {
        person: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Reassign faces on the given image paths to a person (locks identity & rejects old)
    Reassign {
        /// Optional current person to reassign from (required on multi-face photos)
        #[arg(long)]
        from: Option<String>,
        to: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Mark detected faces on the given paths as non-faces (statues, posters, hallucinations)
    NotAFace {
        /// Optional person filter so only faces assigned to this person are marked
        #[arg(long)]
        person: Option<String>,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Hide a background/stranger cluster from matching and autocomplete
    Ignore {
        person: String,
        /// Un-ignore a previously ignored person
        #[arg(long)]
        undo: bool,
    },
    /// Re-run face matching and clustering
    Recluster {
        /// Rebuild all unlocked unnamed `person_NN` clusters from scratch
        #[arg(long)]
        full: bool,
    },
    /// Remove unnamed `person_NN` clusters with fewer than `--min-photos` photos
    Prune {
        /// Minimum distinct photos required to keep an unnamed cluster
        #[arg(long, default_value_t = 3)]
        min_photos: usize,
    },
    /// Assign and lock a single face detection by ID to a person
    AssignFace { face_id: i64, to: String },
    /// Permanently reject a single face detection by ID from its current person
    RejectFace { face_id: i64 },
    /// Permanently mark a single face detection by ID as not-a-face
    NotAFaceId { face_id: i64 },
}

#[derive(Subcommand)]
enum MapsCmd {
    /// Download and convert the world map layers (~20 MB) to ~/.local/share/omapic/maps
    Pull {
        /// Download again even if the files exist
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum RulesCmd {
    /// Re-apply the rule file to every indexed image (after editing it)
    Apply {
        /// Parallel workers for the one-time colour check (default: CPU count)
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Show the facts (camera, colorfulness) and resulting rule tags for photos
    Check {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Print the rule file location (creating the default file if missing)
    Path,
}

#[derive(Subcommand)]
enum CaptionCmd {
    /// Replace the caption of one image
    Set { path: PathBuf, text: String },
    /// Let the next `scan --retag-vlm` regenerate these captions again
    Reset {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
}

#[derive(Subcommand)]
enum TagsCmd {
    /// Permanently reject an AI tag on the given image paths
    Reject {
        tag: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("omapicd: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let db_path = default_db_path(cli.db.as_deref());
    let model_paths = ModelPaths::resolve(cli.models_dir.as_deref());

    match cli.command {
        Cmd::Models { action: ModelsCmd::Pull } => models::pull_all(&model_paths),
        Cmd::Scan { dirs, fast, retag_vlm, cpu, prune, model, ollama_url, backend, jobs } => {
            let mut db = Db::open(&db_path)?;
            let opts = RunOptions { fast_only: fast, retag_vlm, use_cuda: !cpu, prune, ollama_url, vlm_model: model, backend: Backend::resolve(backend)?, jobs };
            pipeline::scan(&mut db, &model_paths, &dirs, &opts)
        }
        Cmd::Watch { dirs, fast, cpu, model, ollama_url, backend } => {
            let mut db = Db::open(&db_path)?;
            let opts = RunOptions { fast_only: fast, retag_vlm: false, use_cuda: !cpu, prune: false, ollama_url, vlm_model: model, backend: Backend::resolve(backend)?, jobs: None };
            pipeline::watch(&mut db, &model_paths, &dirs, &opts)
        }
        Cmd::Status => {
            let db = Db::open(&db_path)?;
            let s = db.status()?;
            println!("Database: {}", db_path.display());
            println!("  images:     {} (stage 1: {}, stage 2 VLM: {})", s.total_images, s.stage1_done, s.stage2_done);
            println!(
                "  faces:      {} ({} named people, {} unnamed clusters)",
                s.total_faces, s.named_people, s.unnamed_clusters
            );
            println!("  tags:       {} distinct", s.total_tags);
            println!("  locations:  {} geotagged", s.geotagged);
            println!("  rejections: {}", s.rejections);
            println!(
                "  models:     faces={} siglip={}",
                if model_paths.has_faces() { "ready" } else { "missing" },
                if model_paths.has_siglip() { "ready" } else { "missing" },
            );
            Ok(())
        }
        Cmd::BackfillLocation => {
            let mut db = Db::open(&db_path)?;
            let (checked, found) = pipeline::backfill_locations(&mut db)?;
            println!("Checked {checked} image(s): {found} geotagged with offline reverse-geocoded locations");
            Ok(())
        }
        Cmd::BackfillDate => {
            let mut db = Db::open(&db_path)?;
            let (checked, corrected) = pipeline::backfill_dates(&mut db)?;
            println!("Checked {checked} image(s): {corrected} had capture date differing from file mtime");
            Ok(())
        }
        Cmd::Prune { paths } => {
            let mut db = Db::open(&db_path)?;
            let removed = if paths.is_empty() { db.prune_missing()? } else { db.delete_paths(&paths)? };
            println!("pruned {removed} image(s) from index");
            Ok(())
        }
        Cmd::People { action } => {
            let mut db = Db::open(&db_path)?;
            match action {
                PeopleCmd::List => {
                    let people = db.list_people()?;
                    if people.is_empty() {
                        println!("No people clustered yet.");
                        return Ok(());
                    }
                    for p in people {
                        let flag = if p.ignored { " [ignored]" } else { "" };
                        let sample = p.sample_path.as_deref().unwrap_or("-");
                        println!("@{:<20} {:>5} photos{flag}   {sample}", p.name, p.count);
                    }
                    Ok(())
                }
                PeopleCmd::Rename { old, new } => {
                    let msg = cluster::rename_or_merge(&mut db, &old, &new)?;
                    println!("{msg}");
                    Ok(())
                }
                PeopleCmd::Reject { person, paths } => {
                    let n = cluster::reject_person(&mut db, &person, &paths)?;
                    println!("rejected @{} on {n} face(s)", db::normalize_person(&person));
                    Ok(())
                }
                PeopleCmd::Reassign { from, to, paths } => {
                    let r = cluster::reassign_person(&mut db, from.as_deref(), &to, &paths)?;
                    let mut msg = format!("reassigned {} face(s) → @{}", r.faces, db::normalize_person(&to));
                    if r.captions_updated > 0 {
                        msg.push_str(&format!(" · {} caption(s) updated", r.captions_updated));
                    }
                    if r.captions_to_check > 0 {
                        msg.push_str(&format!(" · {} caption(s) still name the old person (press e to edit)", r.captions_to_check));
                    }
                    println!("{msg}");
                    Ok(())
                }
                PeopleCmd::NotAFace { person, paths } => {
                    let n = cluster::mark_not_a_face(&mut db, person.as_deref(), &paths)?;
                    println!("marked {n} detection(s) as not-a-face");
                    Ok(())
                }
                PeopleCmd::Ignore { person, undo } => {
                    let msg = cluster::ignore_person(&mut db, &person, !undo)?;
                    println!("{msg}");
                    Ok(())
                }
                PeopleCmd::Recluster { full } => {
                    let (matched, clusters) = cluster::recluster(&mut db, full)?;
                    println!("recluster complete: {matched} matched, {clusters} new clusters");
                    Ok(())
                }
                PeopleCmd::Prune { min_photos } => {
                    let removed = cluster::prune_small_clusters(&mut db, min_photos)?;
                    println!("pruned {removed} unnamed cluster(s) with fewer than {min_photos} photo(s)");
                    Ok(())
                }
                PeopleCmd::AssignFace { face_id, to } => {
                    let msg = cluster::assign_face_by_id(&mut db, face_id, &to)?;
                    println!("{msg}");
                    Ok(())
                }
                PeopleCmd::RejectFace { face_id } => {
                    let msg = cluster::reject_face_by_id(&mut db, face_id)?;
                    println!("{msg}");
                    Ok(())
                }
                PeopleCmd::NotAFaceId { face_id } => {
                    let msg = cluster::mark_face_not_a_face_by_id(&mut db, face_id)?;
                    println!("{msg}");
                    Ok(())
                }
            }
        }
        Cmd::Maps { action: MapsCmd::Pull { force } } => maps::pull(force),
        Cmd::Rules { action: RulesCmd::Apply { jobs } } => {
            let rule_set = rules::RuleSet::load_or_init()?;
            let mut db = Db::open(&db_path)?;
            let jobs = jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
            let (n, tagged, measured) = pipeline::apply_rules(&mut db, &rule_set, jobs)?;
            println!("rule tags applied: {tagged}/{n} images tagged ({measured} colour-checked)");
            Ok(())
        }
        Cmd::Rules { action: RulesCmd::Check { paths } } => {
            let rule_set = rules::RuleSet::load_or_init()?;
            for path in paths {
                let img = image::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let facts = rules::facts_for(&path, Some(rules::colorfulness(&img)));
                println!("{}", path.display());
                println!("  make: {:?}  model: {:?}  lens: {:?}", facts.camera.make, facts.camera.model, facts.camera.lens);
                println!(
                    "  colorfulness: {:.1} ({})",
                    facts.colorfulness.unwrap_or_default(),
                    if facts.colorfulness.unwrap_or(99.0) < rules::BW_MAX_COLORFULNESS { "black & white" } else { "colour" }
                );
                let tags = rule_set.tags_for(&facts);
                let shown: Vec<String> = tags.iter().map(|t| format!("#{t}")).collect();
                println!("  tags: {}", if shown.is_empty() { "(none)".into() } else { shown.join(" ") });
            }
            Ok(())
        }
        Cmd::Rules { action: RulesCmd::Path } => {
            rules::RuleSet::load_or_init()?;
            println!("{}", rules::config_path().display());
            Ok(())
        }
        Cmd::Caption { action: CaptionCmd::Set { path, text } } => {
            let db = Db::open(&db_path)?;
            db.set_caption(&path, &text)?;
            println!("caption saved");
            Ok(())
        }
        Cmd::Caption { action: CaptionCmd::Reset { paths } } => {
            let mut db = Db::open(&db_path)?;
            let n = db.reset_captions(&paths)?;
            println!("{n} caption(s) will be regenerated on the next `scan --retag-vlm`");
            Ok(())
        }
        Cmd::Tags { action: TagsCmd::Reject { tag, paths } } => {
            let mut db = Db::open(&db_path)?;
            let n = db.reject_tag(&tag, &paths)?;
            println!("rejected #{} on {n} image(s)", tag.trim().trim_start_matches('#').to_lowercase());
            Ok(())
        }
    }
}
