# Flock standard library

Import a module to use it, then put its name in front of what you use (see [Modules](LANGUAGE.md#modules-import-and-pub)):

```
import std.string
import std.list

let words = string.split("the cat sat", " ")
show(list.sort(words))                     // ["cat", "sat", "the"]
show(string.join(list.reverse(words), "-"))  // sat-cat-the
```

`import std.list.{sort, sum}` lets you write `sort(...)` and `sum(...)` alone.

Any of these can also be called with [method syntax](LANGUAGE.md#method-syntax-xf), with the value first: `words.sort()` is `list.sort(words)`, and `words.reverse().join("-")` is `string.join(list.reverse(words), "-")`. On its own line, a method call changes the value it's called on: `words.sort()` sorts `words`.

In code you write a library type as `vec.Vec2`, but `show`, `str` and `type_of` print it with its full name, `std.vec.Vec2 { x: 1.0, y: 2.0 }` or `Result[std.json.Json, str]`, so it can't be confused with a project module that has the same name.

Most functions here are **pure**: they only compute a new value from their arguments, so they work the same in every kind of pod. The ones that reach the outside world (`std.io`, `std.fs`, `time.sleep`) or read something that changes between runs (`time.now`, `env.args`, `random_seed`) have an **effect**; see [Effects](#effects). Things that can fail return an `Option` or a `Result` instead of stopping the program.

Built in, with no import: everything in the [Built-in functions](LANGUAGE.md#built-in-functions) table, the map and set functions (`get`, `insert`, `remove`, `contains`, `keys`, `values`, `union`, `intersect`, `difference`, see [Maps and sets](LANGUAGE.md#maps-and-sets)), `Option`, `Result`, and:

| Function | What it does |
|---|---|
| `assert(cond)` | stops the program with "assertion failed" if `cond` is false |
| `assert_eq(a, b)` | stops the program if `a != b`, showing both values |

---

## `std.string`

Positions count characters (not bytes), from 0, as indexing does.

| Function | Result |
|---|---|
| `split(s, sep)` | `[str]`: the parts between each `sep` (`split("a,,b", ",")` is `["a", "", "b"]`; an empty `sep` gives the characters) |
| `join(parts, sep)` | `str`: the parts with `sep` between them |
| `trim(s)` | `s` without spaces, tabs and line breaks at either end |
| `replace(s, old, new)` | every `old` replaced by `new` |
| `starts_with(s, prefix)`, `ends_with(s, suffix)`, `contains(s, part)` | `bool` |
| `find(s, part)` | `Option[int]`: where `part` first appears |
| `slice(s, start, end)` | the characters from `start` up to (not including) `end`; positions past either end are clamped |
| `upper(s)`, `lower(s)` | |
| `repeat(s, n)` | `s` `n` times (up to 268,435,456 characters in all) |
| `chars(s)` | `[str]`: each character |
| `lines(s)` | `[str]`: the lines, without `\n` or `\r\n` |
| `parse_int(s)`, `parse_float(s)` | `Result[int, str]`, `Result[float, str]`: `Err` with a message if `s` isn't a number (spaces around it are fine) |
| `char_code(c)`, `from_char_code(n)` | a character's Unicode number, and back |
| `fixed(x, digits)`, `sci(x)`, `full(x)` | a number as text: with that many decimals (`fixed(3.14159, 2)` is `"3.14"`), with an exponent (`sci(1500.0)` is `"1.5e3"`), or with every digit (`full(1e20)`). The same as `"{x:.2}"`, `"{x:e}"` and `"{x:full}"`, including how halves round (`fixed(2.5, 0)` is `"2"`; see [String interpolation](LANGUAGE.md#string-interpolation)). |
| `pad_left(s, width, fill)`, `pad_right(s, width, fill)` | `s` with `fill` added before it (`pad_left`) or after it (`pad_right`) until it is `width` characters long: `pad_left("7", 3, "0")` is `"007"`, `pad_right("ab", 4, ".")` is `"ab.."`. A string already `width` long or longer is unchanged. `fill` must be one character, and width counts characters, not bytes. The same as `"{s:>8}"` and `"{s:<8}"` with a width computed at run time. O(width) |
| `is_digit(c)`, `is_space(c)`, `is_empty(s)` | `bool` |

## `std.list`

Every function returns a new array; the original is unchanged.

| Function | Result |
|---|---|
| `sort(xs)` | sorted, smallest first (numbers or strings); `NaN`s go last |
| `sort_by(xs, key)` | sorted by `key(x)` (a number or string); equal keys keep their order |
| `reverse(xs)` | |
| `slice(xs, start, end)`, `take(xs, n)`, `drop(xs, n)` | a part of `xs` (out-of-range positions are clamped) |
| `concat(xs, ys)` | `xs` then `ys` (`xs + ys` does the same) |
| `zip(xs, ys)` | `[(A, B)]`: pairs, as long as the shorter array |
| `enumerate(xs)` | `[(int, A)]`: each element with its position |
| `any(xs, f)`, `all(xs, f)` | `bool`; they stop at the first answer |
| `find(xs, f)`, `index_of(xs, f)` | `Option`: the first element where `f(x)` is true, or its position |
| `count(xs, f)` | how many elements `f(x)` is true for |
| `first(xs)`, `last(xs)` | `Option` |
| `sum(xs)`, `product(xs)` | of an array of numbers (`0` / `1` when empty, or `0.0` / `1.0` for floats) |
| `unique(xs)` | the first of each value, in order (O(n log n) for ints, strings, bools and tuples of those; O(n²) for other types, such as floats) |
| `flatten(xss)` | `[[A]]` → `[A]` |
| `chunks(xs, n)` | `[[A]]`: pieces of `n` elements (the last can be shorter) |
| `set_at(xs, i, x)` | a copy with element `i` replaced |
| `repeat(x, n)` | `[x, x, ...]`, `n` times (up to 268,435,456 elements) |
| `is_empty(xs)` | `bool` |

Building an array with `xs = push(xs, x)` in a loop is fast (it grows in place), also on a field or an element (`p.items = push(p.items, x)`).

## `std.map`

| Function | Result |
|---|---|
| `entries(m)` | `[(K, V)]`, in key order |
| `from_entries(pairs)` | a map from `(key, value)` pairs (a later pair wins) |
| `merge(a, b)` | all keys of both; where both have a key, `b`'s value wins |
| `get_or(m, k, default)` | `m[k]`, or `default` if `k` isn't there |

## `std.math`

| Name | |
|---|---|
| `pi`, `tau`, `e`, `inf` | constants (floats) |
| `floor(x)`, `ceil(x)`, `round(x)`, `trunc(x)` | floats (use `int(...)` for an int) |
| `log(x)`, `log2(x)`, `log10(x)` | `-inf` for `0`, `NaN` below `0` (IEEE 754) |
| `is_nan(x)`, `is_inf(x)`, `is_finite(x)` | `bool`: whether `x` is `NaN`, `inf` or `-inf`, or neither (an int is always finite) |
| `sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2(y, x)`, `hypot(x, y)` | radians |
| `radians(deg)`, `degrees(rad)` | |
| `clamp(x, lo, hi)` | `x` kept between `lo` and `hi` (ints or floats); `NaN` stays `NaN` |
| `sign(x)` | `-1`, `0` or `1`, of the same type |
| `lerp(a, b, t)` | `a + (b - a) * t` |
| `div(a, b)`, `mod(a, b)` | Euclidean integer division and remainder: `mod` is never negative and `a == div(a, b) * b + mod(a, b)`. With a positive divisor `div` rounds down: `div(-7, 2)` is `-4`, `mod(-7, 2)` is `1`; with a negative divisor it rounds up: `div(7, -3)` is `-2`, `mod(7, -3)` is `1` (`/` always gives a float, `%` keeps the sign of `a`) |

## `std.bits`

Bitwise operations and wrapping arithmetic on `int` (64 bits, two's complement). Flock has no `&`, `|`, `^`, `<<`, `>>` or `~` operators; these functions take their place. `and`, `or` and `not` are keywords, so the bitwise ones are named `band`, `bor`, `bxor` and `bnot`. All are pure and take O(1) time.

```
import std.bits

let read = 1
let write = bits.shl(1, 1)                  // 2
let perms = bits.bor(read, write)           // 3
show(perms.band(write) != 0)                // true (method syntax)
show(bits.wrapping_mul(4294967296, 4294967296))  // 0
```

| Function | Result |
|---|---|
| `band(a, b)`, `bor(a, b)`, `bxor(a, b)` | bitwise AND, OR, XOR |
| `bnot(a)` | every bit flipped: `bnot(x)` is `-x - 1` |
| `shl(a, n)` | `a` shifted left by `n` bits; bits shifted out are lost, and the result can change sign (`shl(1, 63)` is the smallest int) |
| `shr(a, n)` | **arithmetic** shift right: keeps the sign, so `shr(-8, 1)` is `-4` and `shr(-1, 63)` is `-1` (rounds down, like `math.div(a, 2^n)`) |
| `ushr(a, n)` | **logical** shift right: fills with zeros, so `ushr(-1, 60)` is `15`. Use it to treat an int as 64 unsigned bits (hashes, checksums) |
| `wrapping_add(a, b)`, `wrapping_sub(a, b)`, `wrapping_mul(a, b)` | `a + b`, `a - b`, `a * b`, wrapping around on overflow (modulo 2^64) instead of stopping with "integer overflow" |
| `count_ones(a)` | how many bits are 1 (`count_ones(-1)` is `64`) |
| `leading_zeros(a)`, `trailing_zeros(a)` | 0 bits above the highest 1 bit, or below the lowest; both `64` for `0` |

A shift amount must be from `0` to `63`: shifting by a negative amount or by 64 or more is a runtime error, as integer overflow is, rather than silently giving `0` or wrapping the amount.

## `std.vec`

`Vec2 { x, y }` and `Vec3 { x, y, z }`, with floats.

| Vec2 | Vec3 | |
|---|---|---|
| `vec2(x, y)` | `vec3(x, y, z)` | make one |
| `add`, `sub` | `add3`, `sub3` | |
| `scale(v, k)` | `scale3(v, k)` | |
| `dot` | `dot3` | |
| `length`, `distance`, `normalize` | `length3`, `distance3`, `normalize3` | `normalize` keeps the zero vector as it is |
| `rotate(v, angle)` | `cross(a, b)` | radians, counterclockwise |

## `std.random`

Random numbers come from a **generator value**. Each call returns a number *and the next generator*, so the same seed always gives the same numbers, on every run and in every pod:

```
import std.random

var rng = random.new(42)
for i in 0..3 {
  let (die, next) = random.next_int(rng, 1, 6)
  rng = next
  show(die)
}
```

| Function | Result |
|---|---|
| `new(seed)` | an `Rng` |
| `next_int(rng, lo, hi)` | `(int, Rng)`: from `lo` to `hi`, both included |
| `next_float(rng)` | `(float, Rng)`: from `0.0` up to (not including) `1.0` |
| `next(rng)` | `(int, Rng)`: from `0` up to 2^63 - 1 |
| `shuffle(rng, xs)` | `([A], Rng)` |
| `choice(rng, xs)` | `(A, Rng)` (`xs` must not be empty) |
| `random_seed()` | a seed from the operating system, different on every run |

## `std.json`

```
import std.json

match json.parse("{{\"name\": \"Ada\", \"tags\": [1, 2]}}") {
  Ok(v) => show(json.field(v, "name"), json.stringify(v)),
  Err(e) => show("bad JSON: {e}"),
}
```

(`{{` and `}}` are braces inside a Flock string; see [String interpolation](LANGUAGE.md#string-interpolation).)

A JSON value is a `json.Json`:

```
enum Json { Null, Bool(bool), Num(float), Str(str), Arr([Json]), Obj({str: Json}) }
```

| Function | Result |
|---|---|
| `parse(text)` | `Result[Json, str]`: the error says what's wrong and where. Takes time in proportion to the text's length. Arrays and objects nested more than 500 deep are an `Err`, as are half of a `\uD83D\uDE00` surrogate pair on its own |
| `stringify(j)` | compact JSON text (object keys in sorted order). Control characters are escaped; infinity and NaN, which JSON can't hold, are written as `null`. Whole numbers are written as integers (`3`, `1000000000000000`) up to 2^53 (9007199254740992) and with an exponent above it (`1e16`) |
| `field(j, key)` | `Option[Json]`: an object's value for `key` |

Match on a value with the module's variants: `json.Num(x)`, or `json.Json.Num(x)`.

Numbers are floats, as in JavaScript, so integers are exact only up to 2^53. A larger integer, such as a 64-bit ID, is rounded to the nearest float when parsed: `9007199254740993` reads as `9007199254740992`. If you need such IDs exactly, have the service send them as strings.

## `std.io`

| Function | |
|---|---|
| `print(text)` | prints without a newline (`show` adds one) |
| `eprint(text)` | prints a line to standard error |
| `read_line()` | `Option[str]`: the next line of input without its line ending, or `None` at the end of the input. Inside `pod[isolated]` it's an error: read the input in the main program and pass it to the pod |

## `std.fs`

Paths are relative to the folder `flock` runs in. Errors are messages like `"notes.txt: there is no such file or folder"`.

| Function | Result |
|---|---|
| `read_file(path)` | `Result[str, str]` |
| `read_lines(path)` | `Result[[str], str]`: the lines without their endings |
| `write_file(path, text)` | `Result[(), str]`: creates the file or replaces what it had |
| `append_file(path, text)` | `Result[(), str]`: adds to the end (creating the file if needed) |
| `exists(path)` | `bool` |
| `list_dir(path)` | `Result[[str], str]`: the names in a folder, sorted |
| `remove(path)` | `Result[(), str]`: deletes a file or an empty folder |

```
import std.fs

match fs.read_lines("todo.txt") {
  Ok(lines) => show("{len(lines)} things to do"),
  Err(e) => show("no list: {e}"),
}
```

## `std.env`

| Function | |
|---|---|
| `args()` | `[str]`: the words after the file name, `flock run main.flk a b` gives `["a", "b"]` (also inside an isolated pod). Every word after the file is the program's, `--trace` included: flock's `--trace` goes before the file |
| `env(name)` | `Option[str]`: an environment variable |

## `std.time`

| Function | |
|---|---|
| `now()` | seconds since 1970-01-01 UTC, as a float |
| `clock()` | seconds since the program started (same as the built-in `clock()`) |
| `sleep(seconds)` | waits |

## `std.mailbox`

Messages between pods that run at the same time (see [Mailboxes](LANGUAGE.md#mailboxes-pods-that-talk)). `Mailbox[T]` is a built-in type.

| Function | |
|---|---|
| `new(size)` | `Mailbox[T]`: a new mailbox with room for `size` messages (at least 1). Write the type if nothing else says it: `let box: Mailbox[int] = mailbox.new(100)` |
| `send(box, message)` | puts a message in; waits while the mailbox is full. An error if it's closed |
| `recv(box)` | `Option[T]`: takes the oldest message out; waits while there is none. `None`: the mailbox is closed and empty |
| `try_send(box, message)` | `Result[(), SendError]`: like `send` without waiting; `Err(Full)` or `Err(Closed)` if it wasn't sent |
| `try_recv(box)` | `Result[T, RecvError]`: like `recv` without waiting; `Err(Empty)` if there's no message now, `Err(Closed)` if none will come any more |
| `close(box)` | nothing more can be sent; what's inside can still be read. Closing twice is fine |

They're usually called as methods: `box.send(1)`, `box.recv()`. `for x in box { ... }` goes through the messages until the mailbox is closed and empty. In a `match`, write the errors as `mailbox.Full`, `mailbox.Empty` and `mailbox.Closed`.

## `std.shared`

One value that several pods change (see [Shared values](LANGUAGE.md#shared-values)). `Shared[T]` is a built-in type.

| Function | |
|---|---|
| `new(value)` | `Shared[T]`: a new shared value |
| `update(s, f)` | changes the value: `f` gets it and gives the new one. One update runs at a time. If `f` fails, the value stays as it was |
| `update_get(s, f)` | `T`: the same, and gives the new value |
| `read(s)` | `T`: a copy of the value now; doesn't wait for a running update |

They're usually called as methods: `hits.update((n) => n + 1)`.

## `std.game`

2D games. So far it draws pictures to files; a window, keys and sound are next (see [ROADMAP](../ROADMAP.md)).

You give a list of shapes, and Flock draws them on the GPU, in order: a later shape covers the ones before it. (0, 0) is the top left corner, and y grows downwards.

```
import std.game
import std.vec.{vec2}

let shapes = [
  game.Circle(vec2(100.0, 60.0), 40.0, game.ORANGE),
  game.Text("Hello", vec2(20.0, 120.0), 24.0, game.WHITE),
]
match game.save_picture("hello.png", game.window("Hello", 200, 160), shapes) {
  Ok(_) => show("saved"),
  Err(e) => show("no picture:", e),
}
```

| Shape | Parts |
|---|---|
| `Rect(at, size, color)` | its top left corner, and its width and height as a `Vec2` |
| `Circle(center, radius, color)` | |
| `Line(from, to, width, color)` | `width` is how thick it is |
| `Polygon(corners, color)` | an array of `Vec2`, in order. Corners can point inwards |
| `Text(text, at, size, color)` | its top left corner, and the height of a line. `\n` starts a new line |

| Function | What it does |
|---|---|
| `window(title, width, height)` | a `Window` with a black background; change it with `w.background = game.BLUE` |
| `save_picture(path, window, shapes)` | writes what the window would show to a PNG file, as a `Result`. It needs a GPU (a software one is enough), but no screen |
| `text_size(text, size)` | the width and height of a text, as a `Vec2`: to put it in the middle |
| `rgb(r, g, b)`, `rgba(r, g, b, a)` | a `Color`, each part from 0 to 255. With `a` below 255 you can see through it |

Colors with a name: `BLACK`, `WHITE`, `GRAY`, `RED`, `ORANGE`, `YELLOW`, `GREEN`, `BLUE`, `PURPLE`, `PINK`.

Text uses a built-in font (Inter) with Latin, Greek and Cyrillic letters and some symbols such as `♥ → ✓`. Other characters, like emoji, are drawn as a box.

### Collisions

`Box` and `Ball` are for asking what hits what. They aren't drawn: make a `Rect` or a `Circle` from them for that.

```
import std.game
import std.vec.{vec2, add}

var player = game.box(vec2(90.0, 20.0), vec2(20.0, 30.0))      // its top left corner and its size
let wall = game.box(vec2(100.0, 0.0), vec2(50.0, 200.0))
let coin = game.ball(vec2(85.0, 40.0), 8.0)                    // its center and radius

show(player.overlaps(wall), player.overlaps_ball(coin))        // true true
player.at = add(player.at, player.way_out(wall))
show(player.at.x, player.overlaps(wall))                       // 80.0 false
```

| Function | What it does |
|---|---|
| `a.overlaps(b)` | do two boxes overlap? |
| `a.overlaps_ball(ball)` | do a box and a ball? |
| `a.balls_overlap(b)` | do two balls? |
| `point.in_box(b)`, `point.in_ball(b)` | is a point (the mouse, say) in it? |
| `a.way_out(wall)`, `ball.ball_way_out(wall)` | the shortest move out of `wall`, a box, as a `Vec2`. (0, 0) if they don't overlap. When several ways are as short, up goes first |

- **Touching isn't overlapping:** a box that stands on a floor isn't in it. After a `way_out` they touch.
- **A point on an edge:** the left and top edges are in a box, the right and bottom ones aren't. So with boxes side by side, a point is in one of them. The edge of a ball isn't in it.
- **A box without a width or height** is a point or a line, and overlaps what it's inside of. A ball with radius 0 overlaps nothing.

### Timers

A timer is a value in the game's state. `update` moves it on with `dt`:

```
import std.game

struct State { spawn: game.Timer, enemies: int }

fn update(s: State, dt: float) -> State {
  let (spawn, times) = s.spawn.tick(dt)
  return State { spawn: spawn, enemies: s.enemies + times }
}
var s = State { spawn: game.every(0.5), enemies: 0 }
for _ in 0..180 { s = update(s, 1.0 / 60.0) }
show(s.enemies)                    // 6, in 3 seconds
```

| Function | What it does |
|---|---|
| `every(seconds)` | a `Timer` that goes off again and again. With 0 or less: once in every `tick` |
| `after(seconds)` | a `Timer` that goes off one time. With 0 or less: in the first `tick` |
| `t.tick(dt)` | `(Timer, int)`: the timer `dt` seconds later, and how often it went off in that time. That can be 0, and more than 1 after a long step |
| `t.progress()` | how far along it is, from 0.0 to 1.0 |
| `t.done()` | has a timer made with `after` gone off? |

No time is lost between steps: what's left over counts for the next time. It stays right for hours. To start a timer again, make a new one.

### Tile maps

A map of square tiles, written as text. Each character is a tile, and you choose what it means.

```
import std.game
import std.vec.{Vec2, vec2}

var level = game.tile_map([
  "#######",
  "#..o..#",
  "#######",
], 32.0)                                         // a tile is 32 wide and high

var player = game.box(vec2(40.0, 32.0), vec2(20.0, 30.0))
let moved = level.move_box(player, vec2(50.0, 5.0), "#")
player = moved.box
show(player.at, moved.on_floor)                  // std.vec.Vec2 { x: 90.0, y: 34.0 } true

for cell in level.cells_in(player) {             // pick up coins
  if level.tile(cell) == Some("o") { level.set_tile(cell, ".") }
}
show(level.cells_of("o"))                        // []

let shapes = level.tile_shapes((tile, b) => match tile {
  "#" => [game.Rect(b.at, b.size, game.GRAY)],
  "o" => [game.Circle(level.middle_of(level.cell_at(b.at)), 8.0, game.YELLOW)],
  _ => [],
})
```

A **cell** is a `(column, row)`, counted from `(0, 0)` at the top left.

| Function | What it does |
|---|---|
| `tile_map(rows, tile_size)` | a `TileMap`. Shorter rows get spaces at the end. `m.columns`, `m.rows` and `m.tile_size` are its fields |
| `m.map_size()` | the width and height of the whole map, as a `Vec2` |
| `m.tile(cell)`, `m.tile_at(position)` | the tile there, or `None` outside the map |
| `m.set_tile(cell, tile)` | the map with that tile changed. Outside the map, nothing changes |
| `m.cells_of(tile)` | where all the tiles of one kind are, row by row |
| `m.cell_at(position)` | the cell at a position, also outside the map: `(-1, 0)` is left of it |
| `m.corner_of(cell)`, `m.middle_of(cell)`, `m.box_of(cell)` | a cell's top left corner, its middle, and the whole cell as a `Box` |
| `m.cells_in(b)` | the cells of the map that a box overlaps, not the ones it only touches |
| `m.move_box(b, by, solid)` | moves a box without going through solid tiles, and gives a `Moved` |
| `m.tile_shapes(f)` | the shapes of the whole map. `f(tile, b)` gives the shapes of one tile, and `b` is its `Box` |

`move_box` in detail:

- **`solid` lists the solid tiles:** with `"#="`, both `#` and `=` stop a box.
- **First sideways, then up or down**, so a box slides along walls and floors.
- **No speed is too high:** every tile on the way is looked at, so a box never jumps through a wall, also one tile thick.
- **A `Moved`** has the new `box`, and `on_floor`, `on_ceiling` and `on_wall`: whether something stopped it on the way down, on the way up, or sideways. `on_floor` is only true when `by` goes down, so let gravity pull in every step, also when the player stands.
- **Outside the map nothing is solid.** Put walls around a level to keep everything in.
- **A box that already overlaps a solid tile** isn't stopped by that one, so it can get out.

`tile_shapes` takes about 0.4 ms for a map of 40 x 25 tiles, so a `draw` can call it each time. [`examples/phase9/level.flk`](../examples/phase9/level.flk) draws a level with it.

A Flock built with `cargo build --no-default-features` can't draw: `save_picture` and `text_size` give an error. Collisions, timers and tile maps work.

## `std.pods`

(`pod` is a keyword, so this module is `pods`.)

| Function | |
|---|---|
| `await_all(fs)` | `[T]`: waits for every future, values in the same order |
| `await_any(fs)` | `(int, T)`: waits for the first future to finish; its position and value |
| `await_timeout(f, seconds)` | `Option[T]`: the value, or `None` if the pod isn't done in time (it keeps running; await it again later) |
| `pmap(xs, f)` | like `map`, with the work split into one `pod[thread]` per core; results in order |
| `cores()` | how many threads the computer runs at once |

```
import std.pods

fn slow_square(x: int) -> int { return x * x }
show(pods.pmap([1, 2, 3, 4], slow_square))       // [1, 4, 9, 16]
```

---

## Effects

Every function has an **effect**, worked out by the checker from what it calls:

| Effect | Means | Built-ins with it |
|---|---|---|
| pure | only computes: the same arguments always give the same result | everything not listed below |
| nondet | reads something that changes between runs | `time.now`, `time.clock`, `clock`, `random.random_seed`, `env.args`, `env.env`, `pods.cores`, `pods.await_any`, `pods.await_timeout`, `mailbox.new`, `mailbox.recv`, `mailbox.try_recv`, `shared.new`, `shared.read`, `thread_id`, `pod_id` |
| io | reaches the outside world | `show`, `exit`, everything in `std.io` and `std.fs`, `time.sleep`, `game.save_picture`, `mailbox.send`, `mailbox.try_send`, `mailbox.close`, `shared.update`, `shared.update_get` |

A function that calls an io function is io too, and so on up. Pure functions give the same result in every kind of pod (design rule 7). `pod[thread]` and `pod[isolated]` may run any function; **`pod[gpu]` only runs pure code**, and the error says which call is the problem:

```
error[check]: `fs.read_file` is not allowed in pod[gpu]: it's io (it reaches the outside world), and GPU code can only compute
```

You don't write effects anywhere: they are inferred.

---

## Testing: `flock test`

`flock test <file or folder>` runs every function whose name starts with `test_` (and takes no parameters) in each `.flk` file, and reports each one:

```
tests/std/list_test.flk
  ok    test_sort
  FAIL  test_sum (line 12)
        error[runtime]: assertion failed: 6 is not equal to 7
        ...
13 passed, 1 failed
```

A test fails when it stops with an error, usually a failed `assert` or `assert_eq`; calling `exit()` while testing fails it too. The file's top-level code runs first; `main` is not called. In a folder, every `.flk` file is tested, in the folders inside it too (but not through a symlinked folder). The exit code is non-zero when anything fails, and 2 when a folder can't be read. The library's own tests are in [`tests/std/`](../tests/std): `flock test tests/std/`.

To run one test or a few, add part of their name after the path, or use `--filter`:

```
flock test tests/bank_test.flk deposit      # test_deposit, test_deposit_twice, ...
flock test --filter deposit tests/          # the same, in every file in tests/
```

Only the tests whose name contains the text run; the summary line adds how many were skipped (`2 passed, 0 failed, 5 skipped`). Each file's top-level code still runs. If no test matches, `flock test` prints an error and exits non-zero, so a typo in the name doesn't look like a pass.

---

## Generic bounds

Some library functions only make sense for numbers, or for things that can be sorted. Their type parameters say so:

```
pub extern fn sum[T: num](xs: [T]) -> T        // T must be a number
pub extern fn sort[T: ord](xs: [T]) -> [T]     // T must be a number or a string
```

Calling them with something else is a check error (`list.sum(["a"])`: "expected a number, found str"). Your own generic functions can declare bounds too, which callers must respect. Inside the function, `T` is still any type, so `+` on two `T`s isn't allowed.

## How the library is built

The modules are Flock files in [`std/`](../std), built into the `flock` program. Functions marked `extern fn` there have no body: they run Rust code from `src/interp/stdlib.rs` (for speed, like `sort`, or because Flock can't do it, like wrapping arithmetic for random numbers). Everything else, such as `json`, `vec`, `pods.pmap` and most of `random`, is plain Flock. Only the standard library may use `extern fn`.

Every `pub fn` and `pub extern fn` in `std/` has a `//` comment directly above it saying what it does (a test checks this). The VS Code extension's hover and completion docs are generated from these comments and the signatures: after changing `std/`, run `node vscode-flock/scripts/gen-std-docs.js` (see [vscode-flock/README.md](../vscode-flock/README.md)).
