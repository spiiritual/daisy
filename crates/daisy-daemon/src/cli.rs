//! Command line as the Ubisoft launcher chain passes it. Never fails: anything we don't know is
//! kept in `ignored` and logged, because a launcher update may add flags at any time.

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Cli {
    /// `-upc_uplay_id <id>`
    pub uplay_id: Option<u32>,
    /// `-uplay_steam_mode`
    pub steam_mode: bool,
    /// `-upc_game_starter`
    pub game_starter: bool,
    /// `--bind-stub-pipes`: also accept-and-log on the launcher pipes daisy-daemon doesn't implement.
    pub bind_stub_pipes: bool,
    pub ignored: Vec<String>,
}

impl Cli {
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Self {
        let mut cli = Cli::default();
        let mut args = args.into_iter();
        while let Some(a) = args.next() {
            match a.as_str() {
                "-upc_uplay_id" => match args.next() {
                    Some(v) => match v.parse() {
                        Ok(id) => cli.uplay_id = Some(id),
                        Err(_) => cli.ignored.extend([a, v]),
                    },
                    None => cli.ignored.push(a),
                },
                "-uplay_steam_mode" => cli.steam_mode = true,
                "-upc_game_starter" => cli.game_starter = true,
                "--bind-stub-pipes" => cli.bind_stub_pipes = true,
                _ => cli.ignored.push(a),
            }
        }
        cli
    }
}
