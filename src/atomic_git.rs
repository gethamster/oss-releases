//! Smart HTTP atomic receive-pack with an explicit no-op branch assertion.
//! Git's CLI omits up-to-date refs, so it cannot express this two-ref comparison.
use std::{
    error::Error,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

pub struct AtomicPush<'a> {
    pub dir: &'a Path,
    pub remote: &'a str,
    pub main: &'a str,
    pub branch: &'a str,
    pub merge: &'a str,
    pub expected_main: &'a str,
    pub checkpoint: &'a str,
    pub token_env: Option<&'a str>,
}

fn token(name: Option<&str>) -> Result<Option<String>, Box<dyn Error>> {
    name.map(|name| {
        let value = std::env::var(name).map_err(|_| "configured Git token is unavailable")?;
        if value.is_empty() || value.contains(['\n', '\r']) {
            return Err("invalid configured Git token".into());
        }
        Ok(value)
    })
    .transpose()
}

pub fn authorize_git(command: &mut Command, name: Option<&str>) -> Result<(), Box<dyn Error>> {
    if let Some(value) = token(name)? {
        let count: usize = std::env::var("GIT_CONFIG_COUNT")
            .unwrap_or_else(|_| "0".into())
            .parse()?;
        command
            .env("GIT_CONFIG_COUNT", (count + 1).to_string())
            .env(format!("GIT_CONFIG_KEY_{count}"), "http.extraHeader")
            .env(
                format!("GIT_CONFIG_VALUE_{count}"),
                format!("Authorization: Bearer {value}"),
            );
    }
    command.env("GIT_TERMINAL_PROMPT", "0");
    Ok(())
}

fn packet(body: &mut Vec<u8>, data: &[u8]) {
    body.extend_from_slice(format!("{:04x}", data.len() + 4).as_bytes());
    body.extend_from_slice(data);
}

fn packets(body: &[u8]) -> Result<Vec<&[u8]>, Box<dyn Error>> {
    let mut position = 0;
    let mut output = Vec::new();
    while position < body.len() {
        let header = body
            .get(position..position + 4)
            .ok_or("truncated Git packet")?;
        let length = usize::from_str_radix(std::str::from_utf8(header)?, 16)?;
        position += 4;
        if length == 0 {
            continue;
        }
        if length < 4 {
            return Err("unsupported Git packet".into());
        }
        let data = body
            .get(position..position + length - 4)
            .ok_or("truncated Git packet")?;
        position += length - 4;
        output.push(data);
    }
    Ok(output)
}

fn command_packet(request: &AtomicPush<'_>, pack: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    packet(
        &mut body,
        format!(
            "{} {} refs/heads/{}\0report-status atomic\n",
            request.expected_main, request.merge, request.main
        )
        .as_bytes(),
    );
    packet(
        &mut body,
        format!(
            "{} {} {}\n",
            request.checkpoint, request.checkpoint, request.branch
        )
        .as_bytes(),
    );
    body.extend_from_slice(b"0000");
    body.extend_from_slice(pack);
    body
}

pub fn push(request: AtomicPush<'_>) -> Result<(), Box<dyn Error>> {
    let url = url::Url::parse(request.remote)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("atomic promotion requires a credential-free Git HTTP URL".into());
    }
    if !crate::git::valid_sha(request.merge)
        || !crate::git::valid_sha(request.expected_main)
        || !crate::git::valid_sha(request.checkpoint)
        || !crate::git::valid_ref(request.branch)
        || !crate::git::valid_ref(&format!("refs/heads/{}", request.main))
    {
        return Err("invalid atomic push identity".into());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let base = request.remote.trim_end_matches('/');
    let credential = token(request.token_env)?;
    let authenticate = |req: reqwest::blocking::RequestBuilder| {
        if let Some(token) = &credential {
            req.bearer_auth(token)
        } else {
            req
        }
    };
    let advertisement =
        authenticate(client.get(format!("{base}/info/refs?service=git-receive-pack")))
            .send()?
            .error_for_status()?
            .bytes()?;
    let advert = packets(&advertisement)?;
    let caps = advert.iter().find_map(|packet| {
        packet
            .iter()
            .position(|byte| *byte == 0)
            .map(|index| &packet[index + 1..])
    });
    // Require advertised support, never silently fall back to a main-only write.
    if !caps.is_some_and(|caps| {
        caps.split(|b| b.is_ascii_whitespace())
            .any(|cap| cap == b"atomic")
            && caps
                .split(|b| b.is_ascii_whitespace())
                .any(|cap| cap == b"report-status")
    }) {
        return Err("Git source does not support atomic promotion".into());
    }
    let mut command = Command::new("git");
    command
        .args(["pack-objects", "--stdout", "--revs"])
        .current_dir(request.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let mut input = child.stdin.take().ok_or("pack stdin missing")?;
    write!(
        input,
        "{}\n^{}\n^{}\n",
        request.merge, request.expected_main, request.checkpoint
    )?;
    drop(input);
    let pack = child.wait_with_output()?;
    if !pack.status.success() {
        return Err("cannot package release merge".into());
    }
    let response = authenticate(client.post(format!("{base}/git-receive-pack")))
        .header("Content-Type", "application/x-git-receive-pack-request")
        .header("Accept", "application/x-git-receive-pack-result")
        .body(command_packet(&request, &pack.stdout))
        .send()?
        .error_for_status()?
        .bytes()?;
    let report = packets(&response)?;
    let main = format!("ok refs/heads/{}", request.main);
    let branch = format!("ok {}", request.branch);
    let lines = report
        .iter()
        .map(|packet| std::str::from_utf8(packet).map(str::trim))
        .collect::<Result<Vec<_>, _>>()?;
    if !lines.contains(&"unpack ok")
        || !lines.contains(&main.as_str())
        || !lines.contains(&branch.as_str())
        || lines.iter().any(|line| line.starts_with("ng "))
    {
        return Err("atomic source comparison or Git policy rejected promotion".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn atomic_request_explicitly_asserts_unchanged_run_and_main() {
        let request = AtomicPush {
            dir: Path::new("."),
            remote: "http://walgit/repo.git",
            main: "main",
            branch: "refs/heads/run",
            merge: &"a".repeat(40),
            expected_main: &"b".repeat(40),
            checkpoint: &"c".repeat(40),
            token_env: None,
        };
        let bytes = command_packet(&request, b"");
        let lines = packets(&bytes).unwrap();
        assert!(lines[0].ends_with(b"\0report-status atomic\n"));
        assert_eq!(
            String::from_utf8_lossy(lines[1]),
            format!("{} {} refs/heads/run\n", "c".repeat(40), "c".repeat(40))
        );
        assert!(packets(b"0008x").is_err());
    }
}
