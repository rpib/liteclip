//! Voice clip: say your phrase ("LiteClip that") and the replay is saved.
//!
//! Uses Windows' own offline speech recognizer, limited to the user's phrase(s) only. Because
//! it never tries to understand free speech - it only decides "was that the phrase or not" -
//! it copes well with accents and imperfect English, needs no download, and costs almost no CPU.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use windows::core::{Interface, HSTRING};
use windows::Foundation::Collections::IIterable;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::SpeechRecognition::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use crate::util::log;
use crate::{post, Event};

/// The phrases to listen for: the user's, split on commas, plus "light" spellings of "lite"
/// (the recognizer guesses how made-up words sound; "light clip" is how people say it).
pub fn phrases(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in text.split(',') {
        let p: String = p.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if p.is_empty() {
            continue;
        }
        let light = p.replace("liteclip", "light clip").replace("lite", "light");
        for v in [p, light] {
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out
}

/// Lowest confidence that still counts: strict = high only, normal = medium+, relaxed = low+.
fn accepts(sensitivity: &str, c: SpeechRecognitionConfidence) -> bool {
    let limit = match sensitivity {
        "strict" => SpeechRecognitionConfidence::High,
        "relaxed" => SpeechRecognitionConfidence::Low,
        _ => SpeechRecognitionConfidence::Medium,
    };
    c != SpeechRecognitionConfidence::Rejected && c.0 <= limit.0
}

/// Listening runs while this is alive.
pub struct VoiceClip {
    stop: Arc<AtomicBool>,
}

impl Drop for VoiceClip {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl VoiceClip {
    pub fn start(phrase_text: &str, sensitivity: &str) -> Option<VoiceClip> {
        let list = phrases(phrase_text);
        if list.is_empty() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let sens = sensitivity.to_string();
        std::thread::spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            // the session ends by itself now and then (device change, long silence): restart it
            let (tx, rx) = mpsc::channel::<()>();
            let mut first = true;
            while !st.load(Ordering::SeqCst) {
                match listen(&list, &sens, tx.clone()) {
                    Ok(rec) => {
                        if first {
                            log(&format!("voice clip listening for: {}", list.join(" / ")));
                            first = false;
                        }
                        // wait until stopped, or the session ended
                        loop {
                            if st.load(Ordering::SeqCst) {
                                if let Ok(s) = rec.ContinuousRecognitionSession() {
                                    if let Ok(a) = s.StopAsync() {
                                        let _ = a.join();
                                    }
                                }
                                break;
                            }
                            match rx.recv_timeout(Duration::from_millis(300)) {
                                Ok(()) => break, // ended: start again
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                                Err(_) => break,
                            }
                        }
                        let _ = rec.Close();
                    }
                    Err(e) => {
                        log(&format!("voice clip unavailable: {e}"));
                        if first {
                            post(Event::Notify {
                                msg: "Voice clip couldn't start. Check that a microphone is connected and that Windows \
                                      lets apps use it (Settings > Privacy > Microphone)."
                                    .into(),
                                error: true,
                                file: None,
                            });
                        }
                        first = false;
                        // try again later (e.g. the mic is plugged in again)
                        for _ in 0..100 {
                            if st.load(Ordering::SeqCst) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(300));
                        }
                    }
                }
            }
        });
        Some(VoiceClip { stop })
    }
}

fn listen(list: &[String], sensitivity: &str, ended: mpsc::Sender<()>) -> windows::core::Result<SpeechRecognizer> {
    let rec = SpeechRecognizer::new()?;
    let words: IIterable<HSTRING> = list.iter().map(HSTRING::from).collect::<Vec<_>>().into();
    let c = SpeechRecognitionListConstraint::CreateWithTag(&words, &HSTRING::from("clip"))?;
    rec.Constraints()?.Append(&c.cast::<ISpeechRecognitionConstraint>()?)?;
    let compiled = rec.CompileConstraintsAsync()?.join()?;
    if compiled.Status()? != SpeechRecognitionResultStatus::Success {
        return Err(windows::core::Error::new(windows::core::HRESULT(-1), format!("compile: {:?}", compiled.Status()?.0)));
    }
    // react quickly once the phrase has been said
    rec.Timeouts()?.SetEndSilenceTimeout(TimeSpan { duration: 3_000_000 })?; // 0.3 s
    let session = rec.ContinuousRecognitionSession()?;
    session.SetAutoStopSilenceTimeout(TimeSpan { duration: 24 * 3600 * 10_000_000 })?; // a day
    let sens = sensitivity.to_string();
    session.ResultGenerated(&TypedEventHandler::<SpeechContinuousRecognitionSession, SpeechContinuousRecognitionResultGeneratedEventArgs>::new(
        move |_, args| {
            let Ok(a) = args.ok() else { return Ok(()) };
            let r = a.Result()?;
            if r.Status()? != SpeechRecognitionResultStatus::Success {
                return Ok(());
            }
            let conf = r.Confidence()?;
            let text = r.Text()?.to_string_lossy();
            let ok = !text.is_empty() && accepts(&sens, conf);
            log(&format!("voice: heard \"{text}\" (confidence {}, {:.2}){}", ["high", "medium", "low", "rejected"][conf.0.clamp(0, 3) as usize],
                r.RawConfidence().unwrap_or(0.0), if ok { "" } else { " - ignored" }));
            if ok {
                post(Event::VoiceClip);
            }
            Ok(())
        },
    ))?;
    session.Completed(&TypedEventHandler::<SpeechContinuousRecognitionSession, SpeechContinuousRecognitionCompletedEventArgs>::new(
        move |_, _| {
            let _ = ended.send(());
            Ok(())
        },
    ))?;
    session.StartAsync()?.join()?;
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrase_list() {
        assert_eq!(phrases("LiteClip that"), vec!["liteclip that", "light clip that"]);
        assert_eq!(phrases(" Clip  THAT , lite shot that,,"), vec!["clip that", "lite shot that", "light shot that"]);
        assert!(phrases(" , ").is_empty());
    }

    #[test]
    fn sensitivity() {
        use SpeechRecognitionConfidence as C;
        assert!(accepts("strict", C::High) && !accepts("strict", C::Medium));
        assert!(accepts("normal", C::Medium) && !accepts("normal", C::Low));
        assert!(accepts("relaxed", C::Low) && !accepts("relaxed", C::Rejected));
    }
}
