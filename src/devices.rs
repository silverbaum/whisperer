//! Audio input device listing, selection and resolution via macOS CoreAudio HAL.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputDevice {
    /// CoreAudio AudioDeviceID
    pub id: u32,
    pub name: String,
    pub channels: u32,
    pub is_default: bool,
    /// CoreAudio persistent device UID
    pub uid: String,
}
