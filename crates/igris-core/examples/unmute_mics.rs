use windows::Win32::Media::Audio::{
    eCapture, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};

fn main() -> windows::core::Result<()> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()?; }
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        let count = devices.GetCount()?;
        println!("capture endpoints: {count}");
        for i in 0..count {
            let dev = devices.Item(i)?;
            let vol: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None)?;
            let before_mute = vol.GetMute()?;
            let before_level = vol.GetMasterVolumeLevelScalar()?;
            vol.SetMute(false, std::ptr::null())?;
            vol.SetMasterVolumeLevelScalar(1.0, std::ptr::null())?;
            println!(
                "  [{i}] mute {} -> {}, level {:.2} -> {:.2}",
                before_mute.0, vol.GetMute()?.0, before_level, vol.GetMasterVolumeLevelScalar()?
            );
        }
    }
    Ok(())
}
