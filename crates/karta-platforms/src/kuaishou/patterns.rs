use karta_core::parser::RegisteredPattern;
use karta_core::patterns;

pub(super) fn registered_patterns() -> Vec<RegisteredPattern> {
    patterns![
        "v_kuaishou"    => r"v\.kuaishou\.com/[A-Za-z0-9._?%&+\-=/#]+",
        "kuaishou"      => r"(?:www\.)?kuaishou\.com/[A-Za-z0-9._?%&+\-=/#]+",
        "chenzhongtech" => r"(?:v\.m\.)?chenzhongtech\.com/fw/[A-Za-z0-9._?%&+\-=/#]+",
    ]
}
