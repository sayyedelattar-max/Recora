//! Recording the webcam as its own track beside the screen.
//! The camera is written by a separate ffmpeg process using wall-clock timestamps, so the moment of its
//! first picture can be read back from the file and compared with the moment the screen started.

use crate::ffmpeg;
use anyhow::{anyhow, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now_epoch() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Picks camera names out of what `ffmpeg -list_devices true -f dshow -i dummy` prints (both the old and the new layout).
pub fn parse_devices(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut in_video = false;
    for line in text.lines() {
        let l = line.to_lowercase();
        if l.contains("directshow video devices") {
            in_video = true;
            continue;
        }
        if l.contains("directshow audio devices") {
            in_video = false;
            continue;
        }
        if l.contains("alternative name") {
            continue;
        }
        let q: Vec<&str> = line.split('"').collect();
        if q.len() < 3 {
            continue;
        }
        let name = q[1].trim().to_string();
        let tagged_video = l.contains("(video)");
        let tagged_other = l.contains("(audio)") || l.contains("(none)") && !in_video;
        if name.is_empty() || out.contains(&name) {
            continue;
        }
        if tagged_video || (in_video && !tagged_other && !l.contains("(audio)")) {
            out.push(name);
        }
    }
    out
}

/// Looser reading for layouts the strict one does not know: every quoted name that is not an "alternative name" and not marked audio.
pub fn parse_devices_loose(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let l = line.to_lowercase();
        if l.contains("alternative name") || l.contains("(audio)") || l.contains("audio devices") || !l.contains("dshow") {
            continue;
        }
        let q: Vec<&str> = line.split('"').collect();
        if q.len() >= 3 && !q[1].trim().is_empty() && !l.contains("could not") && !l.contains("error") && !out.contains(&q[1].trim().to_string()) {
            out.push(q[1].trim().to_string());
        }
    }
    out
}

/// Camera names, and the raw ffmpeg text they came from (kept in the log so a missing camera can be diagnosed).
pub fn list_with_raw() -> (Vec<String>, String) {
    if !cfg!(windows) {
        return (Vec::new(), String::new());
    }
    let o = ffmpeg::cmd().args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"]).output();
    let raw = match o {
        Ok(o) => String::from_utf8_lossy(&o.stderr).to_string(),
        Err(e) => format!("could not run ffmpeg: {e}"),
    };
    let mut names = parse_devices(&raw);
    if names.is_empty() {
        names = parse_devices_loose(&raw);
    }
    (names, raw)
}

/// One picture from the camera, so the person can see it works and who is in the frame (cameras cannot be shared, so no live preview).
pub fn snapshot(name: &str, out: &Path) -> Result<()> {
    let _ = std::fs::remove_file(out);
    ffmpeg::run(&["-f", "dshow", "-i", &format!("video={name}"), "-frames:v", "12", "-update", "1", out.to_str().unwrap_or("cam.jpg")])?;
    if out.exists() { Ok(()) } else { Err(anyhow!("The camera gave no picture")) }
}

pub struct CamRec {
    child: Child,
    pub file: PathBuf,
}

impl CamRec {
    pub fn start(name: &str, file: PathBuf) -> Result<CamRec> {
        let input = ["-f".to_string(), "dshow".into(), "-use_wallclock_as_timestamps".into(), "1".into(), "-i".into(), format!("video={name}")];
        Self::start_with(&input, file, "")
    }

    /// `pre_vf`: an extra filter run first (tests use it to stamp frames with the wall clock, which dshow does by itself).
    pub fn start_with(input: &[String], file: PathBuf, pre_vf: &str) -> Result<CamRec> {
        let mut c = ffmpeg::cmd();
        c.args(["-hide_banner", "-y", "-loglevel", "error"]).args(input);
        let vf = if pre_vf.is_empty() { "scale='min(1280,iw)':-2".to_string() } else { format!("{pre_vf},scale='min(1280,iw)':-2") };
        c.args(["-vf", &vf, "-c:v", "libx264", "-preset", "ultrafast", "-crf", "23", "-pix_fmt", "yuv420p", "-fps_mode", "passthrough", "-an"]);
        c.arg(&file);
        c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        let child = c.spawn().map_err(|e| anyhow!("Could not start the camera: {e}"))?;
        Ok(CamRec { child, file })
    }

    /// True while the camera process is still running (it ends early when the camera is busy or unplugged).
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn stop(mut self) -> Option<PathBuf> {
        if let Some(mut i) = self.child.stdin.take() {
            let _ = i.write_all(b"q\n");
            let _ = i.flush();
        }
        let t0 = std::time::Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if t0.elapsed() < Duration::from_secs(10) => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        if self.file.metadata().map(|m| m.len() > 2000).unwrap_or(false) { Some(self.file) } else { None }
    }
}

/// Wall-clock time (seconds since 1970) of the first picture in a file written with wall-clock timestamps.
pub fn first_frame_epoch(path: &Path) -> Option<f64> {
    let out = ffmpeg::cmd().args(["-hide_banner", "-i"]).arg(path).output().ok()?;
    let text = String::from_utf8_lossy(&out.stderr).to_string();
    let i = text.find("start:")? + 6;
    let t: String = text[i..].trim_start().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let v: f64 = t.parse().ok()?;
    if v > 1.0e9 { Some(v) } else { None }
}

/// Copies the camera picture into an MP4 (no re-encoding) so the editor's player and the exporter both read it.
pub fn to_mp4(src: &Path, dest: &Path) -> Result<()> {
    ffmpeg::run(&["-i", src.to_str().unwrap_or(""), "-c", "copy", "-movflags", "+faststart", dest.to_str().unwrap_or("")])?;
    Ok(())
}

/// Where the camera picture sits on the screen recording's timeline: positive means it starts later.
pub fn offset(cam_first: f64, screen_start: f64) -> f64 {
    ((cam_first - screen_start) * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_names_are_read_in_both_layouts() {
        let new = "[dshow @ 0x1] \"Integrated Camera\" (video)\n[dshow @ 0x1]   Alternative name \"@device_pnp_x\"\n[dshow @ 0x1] \"Microphone (Realtek)\" (audio)\n[dshow @ 0x1]   Alternative name \"@device_cm_y\"\n";
        assert_eq!(parse_devices(new), vec!["Integrated Camera".to_string()]);
        let old = "[dshow @ 0x1] DirectShow video devices\n[dshow @ 0x1]  \"Logitech C920\"\n[dshow @ 0x1]     Alternative name \"@device_pnp\"\n[dshow @ 0x1] DirectShow audio devices\n[dshow @ 0x1]  \"Mic\"\n";
        assert_eq!(parse_devices(old), vec!["Logitech C920".to_string()]);
        assert!(parse_devices("nothing here").is_empty());
    }

    #[test]
    fn loose_reading_finds_names_in_an_unknown_layout() {
        let t = "[dshow @ 0x1] \"USB2.0 HD UVC WebCam\"\n[dshow @ 0x1]   Alternative name \"@device_pnp_x\"\n[dshow @ 0x1] \"Microphone\" (audio)\n";
        assert_eq!(parse_devices_loose(t), vec!["USB2.0 HD UVC WebCam".to_string()]);
    }

    #[test]
    fn the_time_of_the_first_camera_picture_is_read_back() {
        let dir = std::env::temp_dir().join("recora_cam1");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("c.mkv");
        let base = 1_800_000_000.5f64;
        ffmpeg::run(&["-f", "lavfi", "-i", "testsrc=size=320x240:rate=15:duration=2", "-c:v", "libx264", "-output_ts_offset", &base.to_string(), f.to_str().unwrap()]).unwrap();
        let t = first_frame_epoch(&f).expect("start time");
        assert!((t - base).abs() < 0.2, "{t}");
        assert_eq!(offset(base + 0.8, base), 0.8);
        assert_eq!(offset(base - 0.3, base), -0.3);
    }

    #[test]
    fn the_camera_process_records_and_stops_cleanly() {
        let dir = std::env::temp_dir().join("recora_cam2");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input: Vec<String> = ["-re", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=15"].iter().map(|s| s.to_string()).collect();
        let mut c = CamRec::start_with(&input, dir.join("cam.mkv"), "").unwrap();
        std::thread::sleep(Duration::from_millis(2500));
        assert!(c.alive());
        let f = c.stop().expect("file");
        let d = ffmpeg::duration(&f).unwrap();
        assert!(d > 1.0 && d < 4.5, "{d}");
    }
}
