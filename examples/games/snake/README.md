# Snake

```
flock run examples/games/snake/main.flk
flock run examples/games/snake/window.flk     # in a window, with the same rules
flock test examples/games/snake/tests/
```

Type `w` `a` `s` `d` and press Enter to turn (`wd` queues two turns), `q` to quit.
Flock reads input a line at a time, so Enter is needed (see issue #46).

| Module | Job | Effects |
|---|---|---|
| `main.flk` | settings (board size, speed, theme) and the game loop | io |
| `game.flk` | the rules: `new_game`, `turn`, `step`, win and loss | pure |
| `board.flk` | the board's size and which cells are on it | pure |
| `direction.flk` | `Dir` and moving one cell | pure |
| `food.flk` | where the next food goes | pure |
| `render.flk` | a game as a frame of text, with swappable `Theme`s | pure |
| `term.flk` | ANSI escape codes | pure |
| `input.flk` | typed lines in the background, as `Command`s | io |

Only `main` and `input` touch the outside world; everything else is tested
in `tests/`, one file per module. To change the look, set `THEME` in `main.flk`
to `render.BLOCKS` or make your own `render.Theme`.
