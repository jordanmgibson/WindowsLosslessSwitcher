#[cfg(windows)]
mod apple_agent_identity;
#[cfg(windows)]
mod background_source;
mod contract;
#[cfg(windows)]
mod pe;
#[cfg(windows)]
mod runtime;

fn main() {
    if std::env::args_os().len() != 1 {
        eprintln!("wls-native-broker accepts no arguments");
        std::process::exit(2);
    }
    #[cfg(windows)]
    if let Err(error) = runtime::run() {
        eprintln!("Native metadata broker stopped: {error}");
        std::process::exit(1);
    }
    #[cfg(not(windows))]
    {
        eprintln!("The native metadata broker requires Windows x64");
        std::process::exit(1);
    }
}
