/// A shareable label cannot make a task with file tools public.
pub fn shareable(marked: bool, has_tools: bool) -> bool {
    marked && !has_tools
}

/// The task itself and its complete ancestry must both permit cloud execution.
pub fn cloud_allowed(opted_in: bool, marked: bool, has_tools: bool, private_path: bool) -> bool {
    opted_in && !private_path && shareable(marked, has_tools)
}

/// Recheck the privacy decision when choosing among healthy, affordable routes.
pub fn eligible_route(cloud: bool, allowed: bool, healthy: bool, fits: bool, idle: bool) -> bool {
    (!cloud || allowed) && healthy && fits && idle
}

/// A missing, ambiguous or post-debit response must retain its reservation.
pub fn local_refusal(trusted: bool, bound: bool, before_debit: bool, verified: bool) -> bool {
    trusted && bound && before_debit && !verified
}

/// Only checked outcomes count. Four samples qualify, 75% promotes, below 50% demotes.
pub fn quality_tier(passed: u32, checked: u32) -> u32 {
    if checked < 4 || passed > checked {
        1
    } else if 4 * passed as u64 >= 3 * checked as u64 {
        2
    } else if 2 * (passed as u64) < checked as u64 {
        0
    } else {
        1
    }
}
