//! Microphone volume lock: keeps Windows' default recording device(s) at a set volume, so apps that
//! "auto adjust" the mic get undone. Same behaviour as MicLockTray (MIT, github.com/dillacorn/MicLockTray).
use windows::{
    core::*,
    Win32::{
        Media::Audio::{Endpoints::*, *},
        System::Com::CLSCTX_ALL,
    },
};
use windows_core::implement;

/// Volume changes arrive on a COM thread; the UI thread does the correcting.
#[implement(IAudioEndpointVolumeCallback)]
struct MicCb;
impl IAudioEndpointVolumeCallback_Impl for MicCb_Impl {
    fn OnNotify(&self, _: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> { crate::post(crate::WM_MIC); Ok(()) }
}

struct Mic {
    id: String,
    vol: IAudioEndpointVolume,
    /// Where the volume ended up after we set it: a coarse driver may not land exactly on the target.
    landed: Option<f32>,
}

pub struct MicLock { mics: Vec<Mic>, cb: IAudioEndpointVolumeCallback }

const CLOSE_ENOUGH: f32 = 0.005;

fn drifted(current: f32, target: f32, landed: Option<f32>) -> bool {
    (current - target).abs() > CLOSE_ENOUGH && landed.is_none_or(|l| (current - l).abs() > CLOSE_ENOUGH)
}

impl MicLock {
    pub fn new() -> Self { Self { mics: vec![], cb: MicCb.into() } }

    pub fn release(&mut self) {
        for m in self.mics.drain(..) { unsafe { let _ = m.vol.UnregisterControlChangeNotify(&self.cb); } }
    }

    /// Attach to the current default mics. Usually one device; the "communications" default can be another.
    pub fn bind(&mut self, en: &IMMDeviceEnumerator) {
        self.release();
        for role in [eConsole, eMultimedia, eCommunications] {
            let _ = unsafe { self.attach(en, role) };
        }
    }

    unsafe fn attach(&mut self, en: &IMMDeviceEnumerator, role: ERole) -> Result<()> {
        let dev = en.GetDefaultAudioEndpoint(eCapture, role)?;
        let id = dev.GetId()?.to_string().unwrap_or_default();
        if self.mics.iter().any(|m| m.id == id) { return Ok(()); }
        let vol: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None)?;
        vol.RegisterControlChangeNotify(&self.cb)?;
        self.mics.push(Mic { id, vol, landed: None });
        Ok(())
    }

    /// The target changed: the old landing point no longer counts as good.
    pub fn retarget(&mut self) { for m in &mut self.mics { m.landed = None; } }

    pub fn ids(&self) -> Vec<String> { self.mics.iter().map(|m| m.id.clone()).collect() }

    /// Put every locked mic back on `target` (0..1). Returns (endpoint id, volume it had) for each one corrected.
    pub fn enforce(&mut self, target: f32) -> Vec<(String, f32)> {
        let mut fixed = vec![];
        for m in &mut self.mics {
            unsafe {
                let Ok(cur) = m.vol.GetMasterVolumeLevelScalar() else { continue };
                if !drifted(cur, target, m.landed) { continue; }
                if m.vol.SetMasterVolumeLevelScalar(target, std::ptr::null()).is_ok() {
                    m.landed = m.vol.GetMasterVolumeLevelScalar().ok();
                    fixed.push((m.id.clone(), cur));
                }
            }
        }
        fixed
    }
}
impl Drop for MicLock { fn drop(&mut self) { self.release(); } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drift() {
        assert!(!drifted(1.0, 1.0, None));
        assert!(!drifted(0.996, 1.0, None));
        assert!(drifted(0.8, 1.0, None));
        // driver rounds 37% to 40%: accept that instead of fighting it forever, but still catch real changes
        assert!(!drifted(0.40, 0.37, Some(0.40)));
        assert!(drifted(0.60, 0.37, Some(0.40)));
    }

    /// Changes the real default mic's volume for a moment, then restores it. Run: cargo test mic -- --ignored
    #[test]
    #[ignore]
    fn locks_real_mic() {
        use windows::Win32::System::Com::*;
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let mut l = MicLock::new();
            l.bind(&en);
            assert!(!l.mics.is_empty(), "no default mic");
            let before: Vec<f32> = l.mics.iter().map(|m| m.vol.GetMasterVolumeLevelScalar().unwrap()).collect();
            for m in &l.mics { m.vol.SetMasterVolumeLevelScalar(0.5, std::ptr::null()).unwrap(); }
            let fixed = l.enforce(1.0);
            let after: Vec<f32> = l.mics.iter().map(|m| m.vol.GetMasterVolumeLevelScalar().unwrap()).collect();
            let again = l.enforce(1.0).len();
            for (m, b) in l.mics.iter().zip(&before) { m.vol.SetMasterVolumeLevelScalar(*b, std::ptr::null()).unwrap(); }
            println!("before {before:?} corrected {fixed:?} after {after:?}");
            assert_eq!(fixed.len(), l.mics.len());
            assert!(after.iter().all(|v| (v - 1.0).abs() < 0.01));
            assert_eq!(again, 0);
        }
    }
}
