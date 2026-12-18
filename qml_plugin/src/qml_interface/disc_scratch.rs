use std::pin::Pin;

use cxx_qt::CxxQtType;
use cxx_qt_lib::QString;

use crate::services::disc_scratch::DiscScratchEngine;

#[cxx_qt::bridge]
mod qobject {
    extern "C++" {
        include!("cxx-qt-lib/qstring.h");
        type QString = cxx_qt_lib::QString;
    }

    extern "RustQt" {
        #[qobject]
        #[qml_element]
        #[qml_singleton]
        type DiscScratch = super::DiscScratchRs;

        #[qinvokable]
        fn set_target(self: Pin<&mut DiscScratch>, desktop_entry: QString, identity: QString);

        #[qinvokable]
        fn scratch(self: Pin<&mut DiscScratch>, direction: f32, intensity: f32);

        #[qinvokable]
        fn is_scratching(self: Pin<&mut DiscScratch>) -> bool;

        #[qinvokable]
        fn is_releasing(self: Pin<&mut DiscScratch>) -> bool;

        #[qinvokable]
        fn is_ducked(self: Pin<&mut DiscScratch>) -> bool;
    }
}

pub struct DiscScratchRs {
    engine: Option<DiscScratchEngine>,
}

impl Default for DiscScratchRs {
    fn default() -> Self {
        let engine = match DiscScratchEngine::new() {
            Ok(engine) => Some(engine),
            Err(err) => {
                eprintln!("[DiscScratch] failed to initialize PipeWire engine: {err}");
                None
            }
        };
        Self {
            engine,
        }
    }
}

impl qobject::DiscScratch {
    fn set_target(self: Pin<&mut Self>, desktop_entry: QString, identity: QString) {
        if let Some(engine) = &self.rust().engine {
            engine.set_target(
                desktop_entry.to_string(),
                identity.to_string(),
            );
        }
    }

    fn scratch(self: Pin<&mut Self>, direction: f32, intensity: f32) {
        if let Some(engine) = &self.rust().engine {
            engine.scratch(
                direction, intensity,
            );
        }
    }

    fn is_scratching(self: Pin<&mut Self>) -> bool {
        self.rust().engine.as_ref().is_some_and(DiscScratchEngine::is_scratching)
    }

    fn is_releasing(self: Pin<&mut Self>) -> bool {
        self.rust().engine.as_ref().is_some_and(DiscScratchEngine::is_releasing)
    }

    fn is_ducked(self: Pin<&mut Self>) -> bool {
        self.rust().engine.as_ref().is_some_and(DiscScratchEngine::is_ducked)
    }
}
