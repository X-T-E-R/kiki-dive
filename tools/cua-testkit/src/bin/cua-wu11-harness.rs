//! WU-1.1 discriminant experiment harness.
//!
//! Usage:
//!   cua-wu11-harness --evidence-dir <dir> [--exp 1|2|3|4|all]
//!
//! Launches the separate `cua-win32-fixture` receiver processes, runs the selected experiments,
//! writes sanitized JSON reports plus `wu11_summary.json` into `--evidence-dir`, and terminates
//! every fixture child before exiting. Must run on an interactive Windows desktop; on any other
//! host the harness exits with code 2 and reports the missing host.

#[cfg(not(target_os = "windows"))]
fn main() -> std::process::ExitCode {
    eprintln!("cua-wu11-harness requires an interactive Windows desktop host");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "windows")]
fn main() -> std::process::ExitCode {
    harness::main()
}

#[cfg(target_os = "windows")]
mod harness {
    use std::{
        fs,
        path::{Path, PathBuf},
        process::ExitCode,
    };

    use clap::Parser;
    use cua_testkit::e2e::{ExperimentVerdict, utc_now};
    use cua_testkit::experiments;
    use serde_json::{Value, json};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Selection {
        One(u8),
        All,
    }

    impl Selection {
        fn experiments(self) -> Vec<u8> {
            match self {
                Self::One(number) => vec![number],
                Self::All => vec![1, 2, 3, 4],
            }
        }
    }

    fn parse_experiment(raw: &str) -> Result<Selection, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Selection::All),
            "1" => Ok(Selection::One(1)),
            "2" => Ok(Selection::One(2)),
            "3" => Ok(Selection::One(3)),
            "4" => Ok(Selection::One(4)),
            other => Err(format!("unsupported experiment {other:?}; expected 1, 2, 3, 4 or all")),
        }
    }

    #[derive(Debug, Parser)]
    #[command(
        name = "cua-wu11-harness",
        about = "Runs the WU-1.1 Win32 discriminant experiments against separate native fixture processes"
    )]
    struct Args {
        /// Directory receiving sanitized JSON reports, summary, and raw fixture artifacts.
        #[arg(long)]
        evidence_dir: PathBuf,
        /// Experiment to run: 1, 2, 3, 4, or all.
        #[arg(long, value_parser = parse_experiment, default_value = "all")]
        exp: Selection,
    }

    pub fn main() -> ExitCode {
        let args = Args::parse();
        if let Err(error) = fs::create_dir_all(&args.evidence_dir) {
            eprintln!(
                "cua-wu11-harness: cannot create evidence dir {}: {error}",
                args.evidence_dir.display()
            );
            return ExitCode::from(2);
        }
        let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("cua-wu11-harness: tokio runtime failed: {error}");
                return ExitCode::from(2);
            }
        };
        let selected = args.exp.experiments();
        let reports = runtime.block_on(experiments::run_selected(&selected, &args.evidence_dir));
        write_outputs(&args.evidence_dir, &selected, &reports)
    }

    fn write_outputs(
        evidence_dir: &Path,
        selected: &[u8],
        reports: &[(u8, cua_testkit::e2e::ExperimentReport)],
    ) -> ExitCode {
        let mut overall = ExperimentVerdict::Pass;
        let mut result_rows = Vec::new();
        for (number, report) in reports {
            let report_file = format!("exp{number}_report.json");
            match serde_json::to_vec_pretty(report) {
                Ok(bytes) => {
                    if let Err(error) = fs::write(evidence_dir.join(&report_file), bytes) {
                        eprintln!("cua-wu11-harness: cannot write {report_file}: {error}");
                        overall = ExperimentVerdict::Fail;
                    }
                }
                Err(error) => {
                    eprintln!("cua-wu11-harness: cannot serialize {report_file}: {error}");
                    overall = ExperimentVerdict::Fail;
                }
            }
            println!("exp{number}: {} ({})", report.status.as_str(), report.case_id);
            for assertion in report.assertions.iter().filter(|assertion| !assertion.passed) {
                println!("  FAILED assertion: {}", assertion.name);
                if let Some(detail) = &assertion.detail {
                    println!("    detail: {detail}");
                }
            }
            if report.status == ExperimentVerdict::Fail {
                overall = ExperimentVerdict::Fail;
            } else if report.status == ExperimentVerdict::Gap && overall == ExperimentVerdict::Pass {
                overall = ExperimentVerdict::Gap;
            }
            result_rows.push(json!({
                "experiment": number,
                "case_id": report.case_id,
                "status": report.status,
                "report_file": report_file,
                "assertions_total": report.assertions.len(),
                "assertions_failed": report.assertions.iter().filter(|assertion| !assertion.passed).count(),
            }));
        }
        if reports.len() != selected.len() {
            overall = ExperimentVerdict::Fail;
        }
        let summary = json!({
            "schema": "rustcua-wu11-summary/v1",
            "generated_utc": utc_now(),
            "host_os": std::env::consts::OS,
            "selected_experiments": selected,
            "results": result_rows,
            "overall_status": overall,
        });
        let summary_pretty: Value = summary;
        if let Ok(bytes) = serde_json::to_vec_pretty(&summary_pretty) {
            if let Err(error) = fs::write(evidence_dir.join("wu11_summary.json"), bytes) {
                eprintln!("cua-wu11-harness: cannot write wu11_summary.json: {error}");
                overall = ExperimentVerdict::Fail;
            }
        }
        println!("overall: {}", overall.as_str());
        match overall {
            ExperimentVerdict::Pass => ExitCode::SUCCESS,
            ExperimentVerdict::Fail => ExitCode::from(1),
            ExperimentVerdict::Gap => ExitCode::from(2),
        }
    }
}
