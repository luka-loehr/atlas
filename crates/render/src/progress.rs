//! Worker-reported telemetry, not proof that output files exist.
use crate::model::Job;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Progress {
    pub seq: u64,
    pub phase: String,
    pub first: u64,
    pub last: u64,
    pub completed: u64,
    pub total: u64,
    pub last_verified_frame: Option<u64>,
    pub elapsed_s: f64,
}
impl Progress {
    fn valid(&self) -> bool {
        !self.phase.trim().is_empty()
            && self.phase.len() <= 80
            && !self.phase.chars().any(char::is_control)
            && self.first <= self.last
            && self
                .last
                .checked_sub(self.first)
                .and_then(|n| n.checked_add(1))
                == Some(self.total)
            && self.completed <= self.total
            && self
                .last_verified_frame
                .is_none_or(|f| (self.first..=self.last).contains(&f))
            && self.elapsed_s.is_finite()
            && self.elapsed_s >= 0.0
    }
}

pub fn apply(job: &mut Job, line: &[u8], now: u64) {
    let Ok(line) = std::str::from_utf8(line) else {
        return;
    };
    let Some(payload) = line.trim_end_matches('\r').strip_prefix("ATLAS_PROGRESS ") else {
        return;
    };
    // JSON-looking records must validate; never publish malformed JSON as telemetry.
    if payload.trim_start().starts_with('{') {
        let Ok(progress) = serde_json::from_str::<Progress>(payload) else {
            return;
        };
        if !progress.valid()
            || job
                .progress_seq
                .or_else(|| job.structured_progress.as_ref().map(|p| p.seq))
                .is_some_and(|seq| progress.seq <= seq)
        {
            return;
        }
        job.progress_seq = Some(progress.seq);
        job.progress = Some(
            format!(
                "{} {}/{}",
                progress.phase, progress.completed, progress.total
            )
            .chars()
            .take(80)
            .collect(),
        );
        job.structured_progress = Some(progress);
    } else {
        job.structured_progress = None;
        job.progress = Some(payload.chars().take(80).collect());
    }
    job.progress_updated_at = Some(now);
}

const MAX_LINE: usize = 4096;
/// Drop an oversized line through its newline, so its suffix cannot spoof a record.
#[derive(Default)]
pub struct Lines {
    partial: Vec<u8>,
    dropping: bool,
}
impl Lines {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                if !self.dropping {
                    lines.push(std::mem::take(&mut self.partial));
                }
                self.dropping = false;
            } else if !self.dropping {
                if self.partial.len() == MAX_LINE {
                    self.partial.clear();
                    self.dropping = true;
                } else {
                    self.partial.push(b);
                }
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn job() -> Job {
        Job::create(
            "0".repeat(32),
            "test".into(),
            &json!({"kind":"shell","entry":"run.sh"}),
            None,
            8192,
        )
        .unwrap()
    }
    fn event(seq: u64) -> String {
        format!(
            "ATLAS_PROGRESS {{\"seq\":{seq},\"phase\":\"render\",\"first\":1,\"last\":600,\"completed\":42,\"total\":600,\"last_verified_frame\":42,\"elapsed_s\":1.5}}"
        )
    }
    #[test]
    fn structured_stale_and_legacy() {
        let mut j = job();
        apply(&mut j, event(2).as_bytes(), 10);
        assert_eq!(j.structured_progress.as_ref().unwrap().seq, 2);
        apply(&mut j, event(1).as_bytes(), 11);
        apply(&mut j, event(2).as_bytes(), 12);
        assert_eq!(j.progress_updated_at, Some(10));
        apply(&mut j, b"ATLAS_PROGRESS encoding", 13);
        assert_eq!(j.progress.as_deref(), Some("encoding"));
        assert_eq!(j.progress_updated_at, Some(13));
        assert!(j.structured_progress.is_none());
        apply(&mut j, event(1).as_bytes(), 14);
        assert_eq!(j.progress.as_deref(), Some("encoding"));
        apply(&mut j, event(3).as_bytes(), 15);
        assert_eq!(j.progress.as_deref(), Some("render 42/600"));
        assert_eq!(j.summary()["structured_progress"]["completed"], 42);
        assert_eq!(j.public()["progress_updated_at"], 15);
        let mut old = serde_json::to_value(&j).unwrap();
        old.as_object_mut().unwrap().remove("structured_progress");
        old.as_object_mut().unwrap().remove("progress_updated_at");
        assert!(
            serde_json::from_value::<Job>(old)
                .unwrap()
                .structured_progress
                .is_none()
        );
    }
    #[test]
    fn terminal_state_retains_progress() {
        let mut j = job();
        apply(&mut j, event(7).as_bytes(), 123);
        j.status = "succeeded".into();
        j.finished_at = Some(124);
        let root =
            std::env::temp_dir().join(format!("atlas-progress-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(j.dir(&root)).unwrap();
        j.save(&root).unwrap();
        let loaded = crate::model::load(&root).unwrap();
        let saved = loaded.get(&j.id).unwrap();
        for view in [saved.public(), saved.summary()] {
            assert_eq!(view["status"], "succeeded");
            assert_eq!(view["progress"], "render 42/600");
            assert_eq!(view["structured_progress"]["seq"], 7);
            assert_eq!(view["progress_updated_at"], 123);
            assert!(view.get("progress_seq").is_none());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn malformed() {
        let mut j = job();
        let payload = event(1);
        for bad in [
            payload.replace("600,\"completed", "0,\"completed"),
            payload.replace("\"completed\":42", "\"completed\":601"),
            payload.replace("\"total\":600", "\"total\":599"),
            payload.replace("\"last_verified_frame\":42", "\"last_verified_frame\":601"),
            payload.replace("1.5", "-1"),
            payload.replace("1.5", "1e999"),
            payload.replace("\"seq\":1", "\"seq\":-1"),
            "ATLAS_PROGRESS {broken".into(),
        ] {
            apply(&mut j, bad.as_bytes(), 1);
            assert!(j.progress.is_none(), "{bad}");
        }
        apply(
            &mut j,
            format!("ATLAS_PROGRESS {}", "é".repeat(100)).as_bytes(),
            2,
        );
        assert_eq!(j.progress.unwrap().chars().count(), 80);
    }
    #[test]
    fn interleaved_bounded_lines() {
        let mut streams = [Lines::default(), Lines::default()];
        assert!(streams[0].push(b"ATLAS_PRO").is_empty());
        assert_eq!(streams[1].push(b"noise\n"), vec![b"noise".to_vec()]);
        assert_eq!(
            streams[0].push(b"GRESS frame 42\r\n"),
            vec![b"ATLAS_PROGRESS frame 42\r".to_vec()]
        );
        assert!(streams[0].push(&vec![b'x'; 100_000]).is_empty());
        assert!(streams[0].partial.len() <= MAX_LINE);
        assert!(streams[0].push(b"ATLAS_PROGRESS spoof\n").is_empty());
        assert_eq!(streams[0].push(b"ATLAS_PROGRESS ok\n").len(), 1);
    }
}
