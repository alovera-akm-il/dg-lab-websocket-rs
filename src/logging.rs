//! Log files that rotate by size and never take more than a fixed total.
//!
//! One file is written at a time, named `dg-lab-YYYYMMDD-HHMMSS-NN.log` (UTC, so names sort in time order). When the
//! file would pass `max_file` bytes a new one is started, and the oldest files are deleted until the closed ones fit in
//! `max_total - max_file`. The file being written can grow to `max_file`, so the directory never holds more than
//! `max_total` bytes, including logs left by earlier runs, which are trimmed when the log opens.
//!
//! Only files that match the naming pattern are ever counted or deleted, so nothing else in the directory is touched.
//! A write that fails is reported once on stderr and then ignored: logging must never be able to stop the program.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use tracing_subscriber::fmt::MakeWriter;

const PREFIX: &str = "dg-lab-";
const SUFFIX: &str = ".log";

struct State {
    dir: PathBuf,
    max_file: u64,
    max_total: u64,
    file: Option<File>,
    path: Option<PathBuf>,
    size: u64,
    /// A failure has been reported and nothing has worked since.
    reported: bool,
}

/// A shared handle to the log; cloning it is cheap, and every clone writes to the same files.
#[derive(Clone)]
pub struct RotatingLog {
    state: Arc<Mutex<State>>,
}

impl RotatingLog {
    /// Opens the log in `dir` (created, private to the user) with a new file. The total is never more than `max_total`
    /// bytes. `max_file` is lowered to at most half of it, so there are always at least two files' worth of history.
    pub fn open(dir: impl Into<PathBuf>, max_file: u64, max_total: u64) -> io::Result<Self> {
        let dir = dir.into();
        let max_file = max_file.min(max_total / 2).max(1);
        let parent_is_new = dir.parent().is_some_and(|p| !p.as_os_str().is_empty() && !p.exists());
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            // logs hold addresses and what was sent, so they are private to the user (a parent we had to create too)
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).ok();
            if let (true, Some(parent)) = (parent_is_new, dir.parent()) {
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).ok();
            }
        }
        let mut s = State { dir, max_file, max_total, file: None, path: None, size: 0, reported: false };
        s.start_new_file()?;
        Ok(Self { state: Arc::new(Mutex::new(s)) })
    }

    /// The file being written now.
    pub fn current_path(&self) -> Option<PathBuf> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).path.clone()
    }

    pub fn dir(&self) -> PathBuf {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).dir.clone()
    }
}

impl State {
    /// Log files in the directory, oldest first (the name is the time), with their sizes.
    fn log_files(&self) -> Vec<(PathBuf, u64)> {
        let mut v: Vec<(PathBuf, u64)> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let ours = name.starts_with(PREFIX) && name.ends_with(SUFFIX);
                let meta = e.metadata().ok().filter(|m| m.is_file())?;
                ours.then(|| (e.path(), meta.len()))
            })
            .collect();
        v.sort();
        v
    }

    /// Deletes the oldest closed files until the closed files fit in what the growing file leaves free.
    fn prune(&self) {
        let budget = self.max_total.saturating_sub(self.max_file);
        let mut files: Vec<(PathBuf, u64)> = self.log_files().into_iter().filter(|(p, _)| Some(p) != self.path.as_ref()).collect();
        let mut total: u64 = files.iter().map(|(_, n)| n).sum();
        while total > budget && !files.is_empty() {
            let (p, n) = files.remove(0);
            if fs::remove_file(&p).is_ok() || !p.exists() {
                total = total.saturating_sub(n);
            } else {
                break; // cannot delete it: do not loop forever
            }
        }
    }

    fn start_new_file(&mut self) -> io::Result<()> {
        self.file = None; // close the old one first, so it counts as closed
        self.path = None;
        self.prune();
        let stamp = utc_stamp(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()));
        // several files can start within one second. The counter is one more than the highest already in that second, not
        // the lowest free one: once older files are pruned a lower number would sort as "older" than a file that is newer.
        let same_second = format!("{PREFIX}{stamp}-");
        let n = self
            .log_files()
            .iter()
            .filter_map(|(p, _)| p.file_name()?.to_str()?.strip_prefix(&same_second)?.strip_suffix(SUFFIX)?.parse::<u32>().ok())
            .max()
            .map_or(0, |m| m + 1);
        let path = self.dir.join(format!("{PREFIX}{stamp}-{n:02}{SUFFIX}"));
        let mut o = OpenOptions::new();
        o.create_new(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        self.file = Some(o.open(&path)?);
        self.path = Some(path);
        self.size = 0;
        Ok(())
    }

    fn write(&mut self, buf: &[u8]) {
        // a single line longer than a whole file is cut, so the cap cannot be broken by one write
        let buf = &buf[..buf.len().min(self.max_file as usize)];
        if (self.file.is_none() || (self.size > 0 && self.size + buf.len() as u64 > self.max_file))
            && let Err(e) = self.start_new_file()
        {
            return self.report(&e);
        }
        let Some(f) = self.file.as_mut() else { return };
        match f.write_all(buf) {
            Ok(()) => {
                self.size += buf.len() as u64;
                self.reported = false;
            }
            Err(e) => {
                self.report(&e);
                self.file = None; // try a fresh file on the next write
            }
        }
    }

    fn report(&mut self, e: &io::Error) {
        if !self.reported {
            self.reported = true;
            eprintln!("dg-lab: cannot write the log file in {}: {e} (logging to the terminal only until it works again)", self.dir.display());
        }
    }
}

impl Write for RotatingLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).write(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for RotatingLog {
    type Writer = RotatingLog;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// `YYYYMMDD-HHMMSS` in UTC, without needing a date library.
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // civil date from days since 1970-01-01 (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Total size of our log files in `dir`.
pub fn total_size(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with(PREFIX) && n.ends_with(SUFFIX)
        })
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("dgl-log-{name}-{}-{}", std::process::id(), rand::random::<u32>()))
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        v.sort();
        v
    }

    #[test]
    fn the_stamp_is_utc_and_sorts_in_time_order() {
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(1_700_000_000), "20231114-221320");
        assert_eq!(utc_stamp(951_782_400), "20000229-000000", "a leap day");
        assert!(utc_stamp(1_700_000_000) < utc_stamp(1_700_000_001));
    }

    #[test]
    fn the_total_never_passes_the_cap_however_much_is_written() {
        let dir = tmp("cap");
        let mut log = RotatingLog::open(&dir, 1_000, 5_000).unwrap();
        let line = [b'x'; 100];
        let mut worst = 0;
        for _ in 0..2_000 {
            log.write_all(&line).unwrap();
            worst = worst.max(total_size(&dir));
        }
        assert!(worst <= 5_000, "the directory reached {worst} bytes");
        assert!(worst >= 4_000, "and it does use the room it has (reached {worst})");
        assert!(files(&dir).len() >= 4, "several files are kept");
    }

    #[test]
    fn a_file_never_passes_its_own_size_and_a_line_is_never_split() {
        let dir = tmp("size");
        let mut log = RotatingLog::open(&dir, 1_000, 10_000).unwrap();
        for i in 0..500 {
            log.write_all(format!("line number {i:04} with some text to fill the space\n").as_bytes()).unwrap();
        }
        for f in files(&dir) {
            let text = fs::read_to_string(dir.join(&f)).unwrap();
            assert!(text.len() <= 1_000, "{f} is {} bytes", text.len());
            assert!(text.is_empty() || text.ends_with('\n'), "{f} ends in the middle of a line");
        }
    }

    #[test]
    fn the_oldest_lines_go_first_and_the_newest_are_kept() {
        let dir = tmp("order");
        let mut log = RotatingLog::open(&dir, 500, 2_000).unwrap();
        for i in 0..400 {
            log.write_all(format!("event {i:04}\n").as_bytes()).unwrap();
        }
        let all: String = files(&dir).iter().map(|f| fs::read_to_string(dir.join(f)).unwrap()).collect();
        assert!(all.contains("event 0399"), "the newest line is kept");
        assert!(!all.contains("event 0000"), "the oldest is gone");
        let n: Vec<u32> = all.lines().map(|l| l[6..].parse().unwrap()).collect();
        assert!(n.windows(2).all(|w| w[0] + 1 == w[1]), "what is kept is one unbroken run, in order");
    }

    #[test]
    fn logs_from_earlier_runs_are_trimmed_when_the_log_opens() {
        let dir = tmp("old");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..20 {
            fs::write(dir.join(format!("dg-lab-20200101-0000{i:02}-00.log")), vec![b'o'; 1_000]).unwrap();
        }
        assert_eq!(total_size(&dir), 20_000);
        let _log = RotatingLog::open(&dir, 1_000, 6_000).unwrap();
        assert!(total_size(&dir) <= 6_000, "left {} bytes", total_size(&dir));
        let left = files(&dir);
        assert!(left.contains(&"dg-lab-20200101-000019-00.log".to_string()), "the newest old file survives");
        assert!(!left.contains(&"dg-lab-20200101-000000-00.log".to_string()), "the oldest does not");
    }

    #[test]
    fn only_our_own_files_are_counted_or_deleted() {
        let dir = tmp("other");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("notes.txt"), vec![b'n'; 50_000]).unwrap();
        fs::write(dir.join("dg-lab-capture.pcap"), vec![b'p'; 50_000]).unwrap();
        fs::write(dir.join("other.log"), vec![b'l'; 50_000]).unwrap();
        let mut log = RotatingLog::open(&dir, 500, 2_000).unwrap();
        for _ in 0..200 {
            log.write_all(&[b'x'; 50]).unwrap();
        }
        for f in ["notes.txt", "dg-lab-capture.pcap", "other.log"] {
            assert_eq!(fs::metadata(dir.join(f)).unwrap().len(), 50_000, "{f} must be left alone");
        }
        assert!(total_size(&dir) <= 2_000);
    }

    #[test]
    fn a_line_longer_than_a_whole_file_cannot_break_the_cap() {
        let dir = tmp("huge");
        let mut log = RotatingLog::open(&dir, 1_000, 4_000).unwrap();
        log.write_all(&vec![b'h'; 100_000]).unwrap();
        log.write_all(b"after\n").unwrap();
        assert!(total_size(&dir) <= 4_000);
    }

    #[test]
    fn the_file_size_is_clamped_so_at_least_two_files_fit() {
        let dir = tmp("clamp");
        let mut log = RotatingLog::open(&dir, 1_000_000, 3_000).unwrap(); // a file larger than the total makes no sense
        for _ in 0..300 {
            log.write_all(&[b'x'; 100]).unwrap();
        }
        assert!(total_size(&dir) <= 3_000);
        assert!(files(&dir).len() >= 2);
    }

    #[test]
    fn a_new_file_never_sorts_before_an_older_survivor_from_the_same_second() {
        // regression: reusing the lowest free counter after pruning put a newer file before an older one
        let dir = tmp("sameSecond");
        let mut log = RotatingLog::open(&dir, 300, 1_200).unwrap();
        for i in 0..300 {
            log.write_all(format!("event {i:04}\n").as_bytes()).unwrap();
        }
        let names = files(&dir);
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        let text: String = names.iter().map(|f| fs::read_to_string(dir.join(f)).unwrap()).collect();
        let n: Vec<u32> = text.lines().map(|l| l[6..].parse().unwrap()).collect();
        assert!(n.windows(2).all(|w| w[0] + 1 == w[1]), "the files read back in the order they were written");
    }

    #[test]
    fn a_missing_parent_directory_is_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tmp("parent");
        let dir = parent.join("dg-lab-websocket");
        RotatingLog::open(&dir, 1_000, 5_000).unwrap();
        assert_eq!(fs::metadata(&parent).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("perm");
        let log = RotatingLog::open(&dir, 1_000, 5_000).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(log.current_path().unwrap()).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_new_run_starts_a_new_file_and_names_never_collide() {
        let dir = tmp("names");
        let a = RotatingLog::open(&dir, 1_000, 10_000).unwrap();
        let b = RotatingLog::open(&dir, 1_000, 10_000).unwrap();
        let (pa, pb) = (a.current_path().unwrap(), b.current_path().unwrap());
        assert_ne!(pa, pb, "two opens in the same second still get different files");
        assert!(pa < pb, "and the later one sorts later");
    }

    #[test]
    fn it_works_as_the_writer_of_a_tracing_subscriber_without_colour_codes() {
        let dir = tmp("tracing");
        let log = RotatingLog::open(&dir, 2_000, 8_000).unwrap();
        let sub = tracing_subscriber::fmt().with_writer(log.clone()).with_ansi(false).with_target(false).finish();
        tracing::subscriber::with_default(sub, || {
            for i in 0..400 {
                tracing::info!("[V4] websocket number {i} from 192.168.1.20 at /v4");
            }
            tracing::warn!("something odd");
        });
        let text: String = files(&dir).iter().map(|f| fs::read_to_string(dir.join(f)).unwrap()).collect();
        assert!(text.contains("INFO [V4] websocket number 399 from 192.168.1.20 at /v4"));
        assert!(text.contains("WARN something odd"));
        assert!(!text.contains('\u{1b}'), "no colour codes in a file");
        assert!(total_size(&dir) <= 8_000);
    }

    #[test]
    fn many_threads_writing_at_once_stay_within_the_cap() {
        let dir = tmp("threads");
        let log = RotatingLog::open(&dir, 1_000, 6_000).unwrap();
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let mut l = log.clone();
                std::thread::spawn(move || {
                    for i in 0..300 {
                        l.write_all(format!("thread {t} line {i}\n").as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(total_size(&dir) <= 6_000);
        for f in files(&dir) {
            let text = fs::read_to_string(dir.join(&f)).unwrap();
            assert!(text.lines().all(|l| l.starts_with("thread ")), "{f} has a torn line");
        }
    }
}
