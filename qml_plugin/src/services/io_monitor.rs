use procfs::process::Process;

pub enum Type {
    Camera,
    Video,
    Microphone,
    Speaker,
    ScreenShare,
}

pub struct Object {
    proc: Process,
    typ: Type,
}

pub mod pw;
