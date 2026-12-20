// Hosting Service Specific Backend code
extern crate redis;
extern crate time;
extern crate tempdir;
extern crate rand;
extern crate rustc_serialize;

use std::path::Path;
use std::thread;
use tempdir::TempDir;

use redis::{Commands, PipelineCommands};

use rustc_serialize::json::Json;

use helpers::{setup_redis, log_redis, download_and_unzip};
use clippy::{ClippyResult, run as run_clippy};

// ## Hosting Services
// The different services a project can be hosted on. They only differ in
// the URLs used to download a snapshot and to look up the SHA of a branch,
// everything else (scheduling, linting, caching) is shared.
#[derive(Clone, Copy)]
pub enum Hosting {
    Github,
    Gitlab,
}

impl Hosting {
    // The name of the service as used in URLs and Redis keys.
    pub fn name(&self) -> &'static str {
        match *self {
            Hosting::Github => "github",
            Hosting::Gitlab => "gitlab",
        }
    }

    // The name of the service as shown to the user in messages.
    pub fn display_name(&self) -> &'static str {
        match *self {
            Hosting::Github => "Github",
            Hosting::Gitlab => "Gitlab",
        }
    }

    // The URL to download the ZIP archive of the project at the given SHA.
    fn archive_url(&self, user: &str, repo: &str, sha: &str) -> String {
        match *self {
            Hosting::Github => {
                format!("https://codeload.github.com/{0}/{1}/zip/{2}",
                        user,
                        repo,
                        sha)
            }
            Hosting::Gitlab => {
                format!("https://gitlab.com/{0}/{1}/repository/archive.zip?ref={2}",
                        user,
                        repo,
                        sha)
            }
        }
    }

    // The API URL to look up the current SHA of a branch.
    pub fn branch_sha_url(&self, user: &str, repo: &str, branch: &str) -> String {
        match *self {
            Hosting::Github => {
                format!("https://api.github.com/repos/{0}/{1}/git/refs/heads/{2}",
                        user,
                        repo,
                        branch)
            }
            Hosting::Gitlab => {
                // Gitlab identifies a project by its full path, so both the
                // project path and the branch have to be URL-encoded.
                format!("https://gitlab.com/api/v4/projects/{0}/repository/branches/{1}",
                        encode_path(&format!("{}/{}", user, repo)),
                        encode_path(branch))
            }
        }
    }

    // Extract the SHA from the JSON response of the branch API.
    pub fn sha_from_json(&self, json: &Json) -> Option<String> {
        let path: &[&str] = match *self {
            Hosting::Github => &["object", "sha"],
            Hosting::Gitlab => &["commit", "id"],
        };
        match json.find_path(path) {
            Some(&Json::String(ref sha)) => Some(sha.to_owned()),
            _ => None,
        }
    }
}

// Percent-encode a value for usage as a path segment in an URL, e.g.
// `Polly-lang/Polly` becomes `Polly-lang%2FPolly`.
fn encode_path(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'...b'Z' | b'a'...b'z' | b'0'...b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{:02X}", byte)),
        }
    }
    encoded
}

// ## Update For Hosting Service
// Given the hosting service, user, repo and SHA, this function fetches the
// git repo and runs clippy in the folder containing the `Cargo.toml` file
// This is the internal function invoked from `schedule_update` in a seperat
// background thread. It will return an Error or the ClippyResult once done.
fn update_for_hosting<F>(hosting: Hosting,
                         user: &str,
                         repo: &str,
                         sha: &str,
                         logger: F)
                         -> Result<ClippyResult, String>
// One interesting feature of this function (and a few others) is the scoped
// `logger` which is passed around. During execution this function is invoked
// multiple times to report on the current state of affairs.
    where F: Fn(&str)
{
    // We start by creating a temporary directory for our checkout
    logger("Creating Temp Directory...");

    if let Ok(temp_dir) = TempDir::new(&format!("{0}_{1}_{2}_{3}",
                                               hosting.name(),
                                               user,
                                               repo,
                                               sha)) {

        // Then we need to download the ZIP-Archive for the given user-repo-sha.
        // Every hosting service has a handy URL to do that directly, which we
        // just pass to the `download_and_unzip` function.
        let source_url = hosting.archive_url(user, repo, sha);


        logger(&format!("Fetching {}", &source_url));
        match download_and_unzip(&source_url, &temp_dir) {
            Ok(files) => {
                // Once unzipped, we report back the files found and try to find the
                // patch containing the 'cargo.toml' file – this iter stops at the first
                // item found.
                logger(&format!("Extracted: \n - {}", files.join("\n - ")));
                match files.iter().find(|item| item.to_lowercase().ends_with("cargo.toml")) {
                    Some(file) => {
                        // Look up the bounding directory for that file, report
                        // that path and execute `run_clippy` in that folder
                        let path = Path::new(file);
                        let parent_directory = path.parent().unwrap();
                        logger(&format!("Cargo file found in {}",
                                        parent_directory.to_string_lossy().into_owned()));
                        run_clippy(parent_directory, logger)
                    }
                    // Report back if there is no `Cargo.toml` file or if there has been
                    // any other error during download_and_unzip.
                    _ => Err(String::from("No `Cargo.toml` file found in archive.")),
                }
            }
            Err(err) => Err(err),
        }
    } else {
        // We could run into some IO error, causing the temporary directory creation to
        // fail. Report that appropriately.
        Err(String::from("Creating temp directory failed"))
    }
}

// ## Schedule Update
// Given the hosting service, the username, repo and SHA, this public function
// will schedule the fetching and running of clippy in a background thread.
pub fn schedule_update(hosting: Hosting, user: &str, repo: &str, sha: &str) {

    // Setup the scope for the background thread. We need to move all
    // variables here to ensure they can't change during thread runtime.
    let user = user.to_owned();
    let repo = repo.to_owned();
    let sha = sha.to_owned();
    let base_key = format!("{0}/{1}/{2}:{3}",
                           hosting.name(),
                           user,
                           repo,
                           sha)
                       .to_owned();

    let result_key = format!("result/{}", base_key).to_owned();
    let lock_key = format!("lock/{}", base_key).to_owned();
    let log_key = format!("log/{}", base_key).to_owned();

    // now spawn the background thread. We create both the redis connection
    // and the logger clojure in here to avoid ownership problems.
    thread::spawn(move || {
        let redis: redis::Connection = setup_redis();
        let logger = |statement: &str| log_redis(&redis, &log_key, statement);

        // Processes could be scheduled at the same time. We use redis to keep
        // a shared lock to ensure we aren't running the same process and write
        // to the same log more than once.
        // See http://redis.io/topics/distlock#correct-implementation-with-a-single-instance
        // to learn more about using redis with distributed locks.

        let random_lock_value : u32 = rand::random::<u32>();
        let _ : bool = redis.set_nx(lock_key.clone(), random_lock_value).unwrap();
        let lock_val : u32 = redis.get(lock_key.clone()).unwrap();
        if  lock_val != random_lock_value {
            // we aren't the ones, who acquired the lock, means someone
            // else is running this process. We should quit immediately.
            return
        }

        // Make sure we expire the key though – in 15min.
        let _ : bool = redis.expire(lock_key.clone(), 900).unwrap();

        // No background thread yet, we are ready to roll: execute `update_for_hosting`
        // and parse the result. If there is ClippyResult, match it to the appropriate
        // status output, otherwise, report the error and set the status to "failed".

        logger("Started Processing");

        let text: String = match update_for_hosting(hosting, &user, &repo, &sha, logger) {
            Ok(result) => {
                match result {
                    ClippyResult::Success => String::from("success"),
                    ClippyResult::WithWarnings(warnings) => format!("{0} warnings", warnings),
                    ClippyResult::WithErrors(errors, _) => format!("{0} errors", errors)
                }
            }
            Err(error) => {
                log_redis(&redis, &log_key, &format!("Failed: {}", error));
                String::from("failed")
            }
        };

        // log the output from clippy and set the result into the redis cache.
        // we are done with our background thread. Rust will take care of cleaning
        // up for us here automatically.
        log_redis(&redis,
                  &log_key,
                  &format!("------------------------------------------\n Clippy's final \
                            verdict: {}",
                           text));
        redis::pipe()
            .cmd("SET")
            .arg(result_key)
            .arg(text.clone())
            .ignore()
            .execute(&redis);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustc_serialize::json::Json;

    #[test]
    fn github_archive_url() {
        assert_eq!(Hosting::Github.archive_url("foo", "bar", "abc123"),
                   "https://codeload.github.com/foo/bar/zip/abc123");
    }

    #[test]
    fn gitlab_archive_url() {
        assert_eq!(Hosting::Gitlab.archive_url("foo", "bar", "abc123"),
                   "https://gitlab.com/foo/bar/repository/archive.zip?ref=abc123");
    }

    #[test]
    fn github_branch_sha_url() {
        assert_eq!(Hosting::Github.branch_sha_url("foo", "bar", "master"),
                   "https://api.github.com/repos/foo/bar/git/refs/heads/master");
    }

    #[test]
    fn gitlab_branch_sha_url_encodes_project_and_branch() {
        assert_eq!(Hosting::Gitlab.branch_sha_url("foo", "bar", "feature/baz"),
                   "https://gitlab.com/api/v4/projects/foo%2Fbar/repository/branches/feature%2Fbaz");
    }

    #[test]
    fn github_sha_from_json() {
        let json = Json::from_str(r#"{"object": {"sha": "abc123"}}"#).unwrap();
        assert_eq!(Hosting::Github.sha_from_json(&json), Some("abc123".to_owned()));
    }

    #[test]
    fn gitlab_sha_from_json() {
        let json = Json::from_str(r#"{"name": "master", "commit": {"id": "def456"}}"#).unwrap();
        assert_eq!(Hosting::Gitlab.sha_from_json(&json), Some("def456".to_owned()));
    }

    #[test]
    fn sha_from_json_missing_path() {
        let json = Json::from_str(r#"{"message": "404 Branch Not Found"}"#).unwrap();
        assert_eq!(Hosting::Gitlab.sha_from_json(&json), None);
    }
}
