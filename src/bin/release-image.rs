use clap::Parser;
use releases::publish::{CliOperations, PublishRequest, publish};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Explicitly publish the current remote-main commit to immutable GAR")]
struct Cli {
    #[arg(long)]
    commit_sha: String,
    #[arg(long)]
    version: String,
    #[arg(long)]
    image: String,
    #[arg(long)]
    project: String,
    #[arg(long)]
    location: String,
    #[arg(long)]
    repository: String,
    #[arg(long)]
    build_bucket: String,
    #[arg(long)]
    builder_service_account: String,
    #[arg(long)]
    submitter_service_account: String,
    #[arg(long, default_value = ".")]
    source: PathBuf,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let receipt = publish(
        &PublishRequest {
            source: cli.source,
            commit_sha: cli.commit_sha,
            version: cli.version,
            image: cli.image,
            project: cli.project,
            location: cli.location,
            repository: cli.repository,
            build_bucket: cli.build_bucket,
            builder_service_account: cli.builder_service_account,
            submitter_service_account: cli.submitter_service_account,
        },
        &CliOperations,
    )?;
    println!("{}", serde_json::to_string_pretty(&receipt)?);
    Ok(())
}
