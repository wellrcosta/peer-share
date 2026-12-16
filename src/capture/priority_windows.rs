//! Lets a share keep running next to a game that uses the whole computer.

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMTSetProcessSchedulingPriorityClass,
};
use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass};

use crate::crash;

/// Puts this app ahead of normal ones on the CPU and the GPU. Sharing works without it, so a
/// refusal is only logged.
// ponytail: stays raised until the app closes; an idle app hardly uses either. Lower it after the
// last share if viewers ever notice.
pub fn raise_priority() {
    let process = unsafe { GetCurrentProcess() };
    // Not HIGH: encoding on the CPU could then starve the game.
    if let Err(error) = unsafe { SetPriorityClass(process, ABOVE_NORMAL_PRIORITY_CLASS) } {
        crash::log(&format!("[priority] CPU: {error}"));
    }
    // Windows may refuse HIGH to apps that don't run as administrator.
    let raised = [D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMT_SCHEDULINGPRIORITYCLASS_ABOVE_NORMAL]
        .into_iter()
        .any(|class| unsafe { D3DKMTSetProcessSchedulingPriorityClass(process, class) }.is_ok());
    if !raised {
        crash::log("[priority] GPU: Windows refused to raise it");
    }
}
