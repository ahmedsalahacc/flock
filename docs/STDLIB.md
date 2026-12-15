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

Every function here is **pure**: it only computes a new value from its arguments, so it works the same in every kind of pod (but not in `pod[gpu]`, which runs only `f32` code). Things that can fail return an `Option` or a `Result` instead of stopping the program.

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
| `is_digit(c)`, `is_space(c)`, `is_empty(s)` | `bool` |

## `std.list`

Every function returns a new array; the original is unchanged.

| Function | Result |
|---|---|
| `sort(xs)` | sorted, smallest first (numbers or strings) |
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
| `unique(xs)` | the first of each value, in order |
| `flatten(xss)` | `[[A]]` → `[A]` |
| `chunks(xs, n)` | `[[A]]`: pieces of `n` elements (the last can be shorter) |
| `set_at(xs, i, x)` | a copy with element `i` replaced |
| `repeat(x, n)` | `[x, x, ...]`, `n` times (up to 268,435,456 elements) |
| `is_empty(xs)` | `bool` |

Building an array with `xs = push(xs, x)` in a loop is fast (it grows in place).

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
| `log(x)`, `log2(x)`, `log10(x)` | runtime error for `x <= 0` |
| `sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2(y, x)`, `hypot(x, y)` | radians |
| `radians(deg)`, `degrees(rad)` | |
| `clamp(x, lo, hi)` | `x` kept between `lo` and `hi` (ints or floats) |
| `sign(x)` | `-1`, `0` or `1`, of the same type |
| `lerp(a, b, t)` | `a + (b - a) * t` |
| `div(a, b)`, `mod(a, b)` | integer division and remainder rounding down: `div(-7, 2)` is `-4`, `mod(-7, 2)` is `1` (`/` always gives a float, `%` keeps the sign of `a`) |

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
| `stringify(j)` | compact JSON text (object keys in sorted order). Control characters are escaped; infinity and NaN, which JSON can't hold, are written as `null` |
| `field(j, key)` | `Option[Json]`: an object's value for `key` |

Match on a value with the module's variants: `json.Num(x)`, or `json.Json.Num(x)`.

---

## Generic bounds

Some library functions only make sense for numbers, or for things that can be sorted. Their type parameters say so:

```
pub extern fn sum[T: num](xs: [T]) -> T        // T must be a number
pub extern fn sort[T: ord](xs: [T]) -> [T]     // T must be a number or a string
```

Calling them with something else is a check error (`list.sum(["a"])`: "expected a number, found str"). Your own generic functions can declare bounds too, which callers must respect. Inside the function, `T` is still any type, so `+` on two `T`s isn't allowed.

## How the library is built

The modules are Flock files in [`std/`](../std), built into the `flock` program. Functions marked `extern fn` there have no body: they run Rust code from `src/interp/stdlib.rs` (for speed, like `sort`, or because Flock can't do it, like wrapping arithmetic for random numbers). Everything else, such as `json`, `vec` and most of `random`, is plain Flock. Only the standard library may use `extern fn`.
