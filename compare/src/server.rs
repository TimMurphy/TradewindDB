//! A PostgreSQL server that only runs during the measurements.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use postgres::NoTls;

use crate::Result;
use crate::engines::{CACHE_MIB, STATEMENT_MIB};

pub struct Server {
    process: Child,
    programs: PathBuf,
    data: PathBuf,
    sockets: PathBuf,
    pub config: postgres::Config,
}

/// The directory of PostgreSQL's programs: one in `PATH`, or else the newest of those where
/// Linux distributions and Homebrew put them.
pub fn find_programs() -> Option<PathBuf> {
    // On Windows, the server can't be reached through a socket in a private directory.
    if !cfg!(unix) {
        return None;
    }
    let complete = |directory: &PathBuf| {
        ["initdb", "postgres", "pg_ctl"]
            .iter()
            .all(|program| directory.join(program).is_file())
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    if let Some(directory) = std::env::split_paths(&path).find(complete) {
        return Some(directory);
    }
    let places = [
        ("/usr/lib/postgresql", ""),
        ("/opt/homebrew/opt", "postgresql@"),
        ("/usr/local/opt", "postgresql@"),
    ];
    places
        .iter()
        .filter_map(|(place, prefix)| {
            let entries = fs::read_dir(place).ok()?.flatten();
            entries
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let version: u32 = name.strip_prefix(prefix)?.parse().ok()?;
                    Some((version, entry.path().join("bin")))
                })
                .filter(|(_, directory)| complete(directory))
                .max()
        })
        .max()
        .map(|(_, directory)| directory)
}

impl Server {
    pub fn start(programs: &Path, directory: &Path) -> Result<Server> {
        let data = directory.join("postgres");
        let log_path = directory.join("postgres.log");
        let log = File::create(&log_path)?;
        let made = Command::new(programs.join("initdb"))
            .args(["--username=compare", "--auth=trust"])
            .args(["--locale=C", "--encoding=UTF8", "-D"])
            .arg(&data)
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .status()?;
        let failed = |what: &str| -> crate::Error {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            format!("{what}. Its output:\n{}", log.trim_end()).into()
        };
        if !made.success() {
            return Err(failed("PostgreSQL's initdb failed"));
        }

        // The name of a socket can only have about 100 bytes, so this isn't with the data.
        // Nobody else can connect, because the directory is private.
        let sockets = std::env::temp_dir().join(format!("tw-compare-{}", std::process::id()));
        private_directory(&sockets)?;
        let mut command = Command::new(programs.join("postgres"));
        command.arg("-D").arg(&data).arg("-k").arg(&sockets);
        command.args(["-c", "listen_addresses="]);
        command.args(["-c", &format!("shared_buffers={CACHE_MIB}MB")]);
        command.args(["-c", &format!("work_mem={STATEMENT_MIB}MB")]);
        if cfg!(target_os = "macos") {
            // Otherwise a commit doesn't wait until the disk has it.
            command.args(["-c", "wal_sync_method=fsync_writethrough"]);
        }
        let process = command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn();
        let process = match process {
            Ok(process) => process,
            Err(error) => {
                let _ = fs::remove_dir_all(&sockets);
                return Err(error.into());
            }
        };

        let mut config = postgres::Config::new();
        config.user("compare").dbname("postgres");
        #[cfg(unix)]
        config.host_path(&sockets);
        // From here on, dropping it stops the server.
        let mut server = Server {
            process,
            programs: programs.to_owned(),
            data,
            sockets,
            config,
        };
        let start = Instant::now();
        while let Err(error) = server.config.connect(NoTls) {
            if server.process.try_wait()?.is_some() {
                return Err(failed("PostgreSQL didn't start"));
            }
            if start.elapsed() > Duration::from_secs(30) {
                let error = crate::explain(&error);
                return Err(failed(&format!("PostgreSQL can't be reached: {error}")));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(server)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let stopped = Command::new(self.programs.join("pg_ctl"))
            .args(["stop", "--silent", "--mode=fast", "-D"])
            .arg(&self.data)
            .status();
        if !stopped.is_ok_and(|status| status.success()) {
            let _ = self.process.kill();
        }
        let _ = self.process.wait();
        let _ = fs::remove_dir_all(&self.sockets);
    }
}

fn private_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    Ok(builder.create(path)?)
}
