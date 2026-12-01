# Scripted input for test runs

`--autopress` with `ITC_AUTOPRESS_SEQ=@scripts/autopress/<script>.txt` presses one step every
90 presented frames (3 s at 30 frames/s), from frame 150; the last step repeats. A step is
held for 8 frames, or for the whole period with `!`.

Syntax: steps separated by spaces, commas or new lines, `#` comments. A step is buttons
joined by `+`: `S`/`START`, `BACK`, `A`, `B`, `X`, `Y`, `U`, `D`, `L`, `R`, `LB`, `RB`,
`LT`, `RT` (triggers fully pressed), `-` (nothing). Suffixes: `!` (whole period), `*N`
(N times). `ITC_AUTOPRESS_PERIOD` changes the period, `ITC_AUTOPRESS_UNTIL` stops at a frame.

The frame counts depend on load times, so start from a fresh `--user` dir (one per run, so
saves don't leak between runs) and check with `ITC_DUMP_FRAMES=dir:150`.

```
nix-shell --run 'ITC_AUTOPRESS_SEQ=@scripts/autopress/lose_first_race.txt \
  target/release/itc /path/to/game --headless --seconds 260 --log-dir build/run \
  --user build/user1 --autopress'
```

| script | what |
|---|---|
| `lose_first_race.txt` | title, profile, Quest Mode, New Game, buys the RX-8, the story intro, loses the first battle race (~frames 3100-4270), then presses A |
| `throttle_first_race.txt` | as above, but holds the accelerator through the race (~frames 3160-3860) and wins it; back in the garage (Iwasaki's dialog ~frame 4050, garage menu ~4470) |
| `save_after_first_race.txt` | as `throttle_first_race.txt`, then Garage > System > Save Game Data > Yes: writes `content/00000001/SystemData.bin/TXR_DATA_1` (~frame 6100, "Game data has been saved." ~6300; run ~210 s) |
| `continue_after_load.txt` | with a user dir holding that save: the game loads it after the profile (~26 s, "Loaded game data successfully."), then A+START from there on: Quest Mode resumes the saved game (1,500,000 CP, Wed, day 2), Course In ~frame 1800, the RX-8 on the C1 ~2700 |
| `system_menu.txt` | fresh user dir: main menu > System (Game Config ... Load Game Data; no save there) |
