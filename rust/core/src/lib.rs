macro_rules! println {
    ($($arg:tt)+) => { $crate::diagnostics::write(false, ::std::format_args!($($arg)+)) };
}

macro_rules! eprintln {
    () => { $crate::diagnostics::write(true, ::std::format_args!("")) };
    ($($arg:tt)+) => { $crate::diagnostics::write(true, ::std::format_args!($($arg)+)) };
}

pub mod bluetooth;
pub mod diagnostics;
pub mod engine;
pub mod extract;
pub mod firmware;
mod cpu;
pub mod font;
pub mod import;
pub mod nand;
pub mod package;
