# Flock Language Reference

This describes **everything Flock supports today (Phases 1–8 and step A of Phase 9)**. The standard library is described in [STDLIB.md](STDLIB.md). Features planned for later phases are listed at the end.

- [Running Flock](#running-flock)
- [Program structure](#program-structure)
- [Modules: `import` and `pub`](#modules-import-and-pub)
- [Comments and lines](#comments-and-lines)
- [Types](#types)
- [Variables: `let` and `var`](#variables-let-and-var)
- [Operators](#operators)
- [Blocks and `if`](#blocks-and-if)
- [Loops](#loops)
- [Functions](#functions)
- [Method syntax: `x.f(...)`](#method-syntax-xf)
- [Lambdas](#lambdas)
- [Structs](#structs)
- [Tuples](#tuples)
- [Maps and sets](#maps-and-sets)
- [Enums](#enums)
- [`match`](#match)
- [Option and Result](#option-and-result)
- [Generics](#generics)
- [Type inference and conversions](#type-inference-and-conversions)
- [Unused values](#unused-values)
- [Pods: running calls on other threads and processes](#pods-running-calls-on-other-threads-and-processes)
- [GPU pods: `pod[gpu]`](#gpu-pods-podgpu)
- [Scoping rules](#scoping-rules)
- [Arrays, strings and ranges](#arrays-strings-and-ranges)
- [Built-in functions](#built-in-functions)
- [Errors](#errors)
- [The REPL](#the-repl)
- [Keywords](#keywords)
- [Not yet supported](#not-yet-supported)

---

## Running Flock

```
flock run <file.flk> [args]  Check, then run a program (args: see std.env)
flock run --trace <file>  ...and log when pods start, finish and are awaited
flock run --record <rec> <file>   ...and write down what the player of a game does
flock run --replay <rec> <file>   ...and play that game again
flock check <file.flk>    Check a program for errors without running it
flock test <file|folder>  Run every test_* function (see STDLIB.md)
flock test <f> <name>     ...only the tests whose name contains <name>
                          (or --filter <name>)
flock gpus                List the GPUs Flock can see, and which one pod[gpu] uses (FLOCK_GPU picks)
flock gpu-plan <file>     Show how each pod[gpu] function is split into GPU kernels
                          (add --wgsl to print the shader code)
flock bench <file.flk>    Run the program with every pod call inline, on threads,
                          isolated and on the GPU, and compare the times
flock repl                Interactive session
flock --version           Print the version
flock help                Show help
```

Source files use the `.flk` extension and UTF-8 text. (Without `cargo install --path .`, use `cargo run -- run file.flk`.)

**Every program is checked before it runs.** If the checker finds a type error, a scoping mistake or an unused value, it reports it and **nothing runs**, not even the lines before the error.

---

## Program structure

A program is a list of statements run **top to bottom**. Functions (`fn`) and structs (`struct`) can be declared anywhere at the top level and used before their definition.

If the program defines `fn main()`, the runtime calls it **automatically after** all top-level statements have run. `main` must take no parameters.

```
show("top-level code runs first")

fn main() {
  show("then main")
}
```

Both styles work: a script with only top-level statements, or a program built around `main`.

---

## Modules: `import` and `pub`

A program can use code from other files, and from the standard library. Imports work like Go's packages:

```
import std.math                    // the standard library's `math` module
import "geometry"                  // geometry.flk, or the folder geometry/, in the project root
import "game/enemies"              // game/enemies.flk or game/enemies/: used as `enemies`
import "geometry" as geo           // the same module, called `geo` here
import "geometry".{Point, dist}    // also use these two without `geometry.`

let p = geometry.Point { x: 3.0, y: 4.0 }
show(geometry.dist(p, geometry.origin), math.pi)
show(dist(p, Point { x: 0.0, y: 0.0 }))
```

**Paths start at the project root**, not at the importing file, and have no `.flk`. So `import "geometry"` means the same module from `main.flk`, from `game/level.flk`, or from any other file in the project, and moving a file doesn't change what its imports mean. (Moving a *module* still means changing the imports that name it, as in Go.)

**The project root** is the nearest folder at or above the main file that has a `flock.mod` file (one line, `project <name>`, which for now only marks the root). Without one, the main file's folder is the root, so a small script next to its modules needs no setup.

```
mygame/
  flock.mod             // project mygame
  main.flk              // import "geometry", import "game/enemies"
  geometry/
    point.flk           // pub struct Point ...
    dist.flk            // uses Point and point.flk's private helpers directly
  game/
    enemies.flk         // import "geometry" here means mygame/geometry/ too
```

**A module is a file or a folder.** `import "geometry"` loads `geometry.flk`, or, if there's a folder `geometry/`, every `.flk` file directly in it, together as one module: they share their names (private ones too) without importing each other, so a big module can be split into files. Hidden files (names starting with `.`, such as an editor's lock files) are left out. Having both `geometry.flk` and `geometry/` is an error, and so is importing a file that's already part of an imported folder module (`import "geometry"` with `import "geometry/point"`), or the folder the main file is in. A project folder can't be named `std`: that name is the standard library's.

In a module, **`pub`** marks what other modules may use; everything else stays private to the module:

```
pub struct Point { x: float, y: float }
pub let origin = Point { x: 0.0, y: 0.0 }
pub fn dist(a: Point, b: Point) -> float { return sqrt(sq(a.x - b.x) + sq(a.y - b.y)) }
fn sq(x: float) -> float { return x * x }   // private to the module
```

- **Using a module's names:** write the module's name and a dot: `geometry.dist(...)`, `geometry.Point { ... }`, the type `geometry.Point`, and a variant of one of its enums as `geometry.Ring(...)` or `geometry.Shape.Ring(...)` (also `geometry.Rect { w: 1.0, h: 2.0 }` and `geometry.Shape.Rect { ... }` for a variant with named fields, and both forms in patterns). `.{a, b}` after the import lets you write `a` and `b` alone; `.{Shape}` also lets you write `Shape`'s variants alone.
- **The module's name** is the last part of its path (`enemies` for `"game/enemies"`), or `std.<name>`'s `<name>` (`math`); `as` picks another one, and is needed when that last part is a keyword (`import "x/match" as matching`). Two modules with the same last part (`"game/util"`, `"ui/util"`, or `std.math` and `"lib/math"`) are different modules: import one of them `as` another name.
- **Each module has its own top-level names**, so two modules can both have a `sq` function, and so can your program. A module sees only its own names, what it imports, the built-ins and `Option`/`Result`: never the program's own top-level names, and never another module's private ones (including its enums' variants).
- **No hidden clashes:** an import's name can't also be a top-level name of the same file (`import std.math` and `let math = ...`, or `.{dist}` and `fn dist`), and two imports can't have the same name: give one another name with `as`. Inside a function, a local variable may still hide a module's name.
- **Each module is loaded once**, however many files import it. Modules can import other modules, but not in a circle.
- **Top-level code in a module** (its `let`s, `var`s and statements) runs once, before the program's own code. As in a program, its functions see its top-level `let`s but not its `var`s. A module's `main` is not called.
- Errors inside a module point at the module's file and line.
- Imports go at the top level of a file. `./`, `../` and `.flk` in an import are errors that say what to write instead.
- Isolated pods get the same modules, without reading the files again.

The standard library (`std.string`, `std.list`, `std.map`, `std.math`, `std.bits`, `std.vec`, `std.random`, `std.json`, `std.io`, `std.fs`, `std.env`, `std.time`, `std.pods`, `std.mailbox`, `std.shared`) is described in [STDLIB.md](STDLIB.md), along with [effects](STDLIB.md#effects) and [`flock test`](STDLIB.md#testing-flock-test).

---

## Comments and lines

```
// A line comment runs to the end of the line.

show(1); show(2)      // `;` separates statements on one line

let total = 1 +       // an operator at the end of a line
            2 +       // continues the expression
            3

let xs = [            // newlines are allowed inside ( ), [ ], { } after commas
  1,
  2,
]                     // trailing commas are fine
```

- A statement ends at a **newline** or `;`.
- To split a long expression, **end the line with the operator**. A line that *starts* with an operator begins a new statement, which the checker then reports as an [unused value](#unused-values).
- There are no block comments yet. Windows (`\r\n`) line endings are fine.

---

## Types

| Type | Written | Examples | Notes |
|---|---|---|---|
| integer | `int` | `42`, `-7`, `1_000_000` | 64-bit signed. Overflow is an **error**, never a silent wrap (`std.bits` has `wrapping_add` and friends for when wrapping is wanted). |
| float | `float` | `3.14`, `0.5`, `2.0`, `1e9`, `2.5e-3` | 64-bit. Needs digits on both sides of `.`. A number with an exponent (`1e9`) is always a float. Shown with a decimal (`3.0`), as the shortest text that reads back as the same number. Very large or very small ones get an exponent: `1e308`, `1.5e-7` (from 1e16 up, and below 1e-5). `"{x:.2}"` picks another format (see [String interpolation](#string-interpolation)). Follows **IEEE 754**, as on the GPU: `1.0 / 0.0` is `inf`, `-1.0 / 0.0` is `-inf`, `0.0 / 0.0`, `sqrt(-1.0)` and `math.log(-1.0)` are `NaN`. These are shown as `inf`, `-inf` and `NaN`, and `float(...)` reads that text back. `math.is_nan`, `math.is_inf` and `math.is_finite` test for them. See [inf and NaN](#inf-and-nan). |
| 32-bit float | `f32` | `f32(2.5)`, or a literal where an `f32` is expected | What GPUs compute with. See [f32](#f32-32-bit-floats). |
| boolean | `bool` | `true`, `false` | Lowercase only. |
| string | `str` | `"hello"`, `"line\n"`, `"score: {score}"` | UTF-8 text. Escapes: `\n` `\r` `\t` `\"` `\\`. `{...}` puts a value in the string; `{{` and `}}` are literal braces. See [String interpolation](#string-interpolation). Immutable. |
| array | `[T]` | `[1, 2, 3]` is `[int]`, `[[1], [2]]` is `[[int]]` | All elements have the **same type**. |
| range | `range` | `0..10` | Integers from start up to **but not including** end. Lazy. |
| function | `fn(T, U) -> R` | `fn(int) -> bool`, `fn(str)` | `fn(str)` returns nothing. |
| future | `Future[T]` | `pod[thread] f(x)` | A result that's still being computed. `await` gives the `T`. See [Pods](#pods-running-calls-on-other-threads-and-processes). |
| mailbox | `Mailbox[T]` | `mailbox.new(100)` | A queue for messages between pods. A copy is the same mailbox. See [Mailboxes](#mailboxes-pods-that-talk). |
| shared value | `Shared[T]` | `shared.new(0)` | One value that several pods change. A copy is the same `Shared`. See [Shared values](#shared-values). |
| struct | its name | `Point` | See [Structs](#structs). |
| tuple | `(T, U, ...)` | `(1, "one")` is `(int, str)` | A fixed number of values, each with its own type. See [Tuples](#tuples). |
| map | `{K: V}` | `{"a": 1}` is `{str: int}` | Values looked up by key. See [Maps and sets](#maps-and-sets). |
| set | `{T}` | `set([1, 2])` is `{int}` | Values without duplicates. See [Maps and sets](#maps-and-sets). |
| unit | `()` | `()` | "No value". What `show` and functions without a return value produce. Write it as `()`: `Ok(())`, `let u = ()`. |

`type_of(x)` returns the **exact type** of any expression, written the same way as in annotations:

```flock
type_of(42)                    // "int"
type_of([[1.5]])               // "[[float]]"
type_of(Point { x: 1, y: 2 })  // "Point"
type_of((x) => x > 1)          // "fn(int) -> bool" once x's type is known
type_of(add)                   // "fn(int, int) -> int"
type_of([])                    // "[_]"  (`_` = not determined by anything yet)
```

The checker works these out before the program runs, including types inferred later in the program, so `type_of` costs nothing at run time. For the same reason, `type_of` can't name a type parameter: inside `fn f[T](x: T)`, `type_of(x)` is a check error, because `T` is a different type at each call.

**Values behave as copies** (all but [mailboxes](#mailboxes-pods-that-talk) and [shared values](#shared-values)). Assigning or passing an array or struct never lets two places change the same data:

```
var a = [1, 2, 3]
var b = a
b[0] = 99
show(a, b)        // [1, 2, 3] [99, 2, 3]
```

Internally this is copy-on-write, so copying is free until something is modified.

---

## Variables: `let` and `var`

```
let name = "Flock"         // immutable; type inferred as str
var count = 0              // mutable; type inferred as int
count = count + 1          // only `var` can be reassigned
count = "ten"              // error: expected int, found str

let ratio: float = 1       // with a type annotation (1 becomes 1.0)
let _ = expensive()        // `_` discards a value on purpose
```

- `let` bindings can't be reassigned. A variable's **type never changes**.
- **Shadowing** is allowed: declaring the same name again creates a new binding, which may have a different type.
  ```
  let x = 5
  let x = "five"     // new binding; the old one is hidden
  ```
- A top-level `let`/`var` can't reuse the name of a function.
- A function can read a top-level `let` constant only after that `let` has run; reading it earlier is a runtime error (`K is used before let K = ... has run`).
- Names: letters, digits and `_`, not starting with a digit. Unicode letters are allowed. Keywords can't be names.
- A variable is visible from its declaration to the end of the enclosing block `{ }`.

---

## Operators

From **loosest** to **tightest** binding:

| Precedence | Operators | Meaning |
|---|---|---|
| 1 | `or` | Logical OR (short-circuits) |
| 2 | `and` | Logical AND (short-circuits) |
| 3 | `not` | Logical NOT (prefix) |
| 4 | `==` `!=` `<` `<=` `>` `>=` | Comparison (**can't be chained**) |
| 5 | `..` | Range |
| 6 | `+` `-` | Add, subtract, join |
| 7 | `*` `/` `%` | Multiply, divide, remainder |
| 8 | `-` | Negation (prefix) |
| 9 | `f(x)` `xs[i]` `p.x` | Call, index, field |

Use parentheses to override: `(1 + 2) * 3`.

### Arithmetic

| Expression | Result | Rule |
|---|---|---|
| `7 + 2`, `7 - 2`, `7 * 2` | `9`, `5`, `14` | int with int stays int |
| `10 / 4`, `9 / 3` | `2.5`, `3.0` | **`/` always gives a float** |
| `7 % 3`, `-7 % 3` | `1`, `-1` | remainder takes the sign of the left side |
| `2 * 1.5` | `3.0` | mixing int and float gives a float |
| `1 / 0`, `5 % 0` | runtime error | an **int** divided by zero is an error |
| `1.0 / 0.0`, `0.0 / 0.0`, `5.0 % 0.0` | `inf`, `NaN`, `NaN` | floats follow IEEE 754 (see [inf and NaN](#inf-and-nan)) |
| `9223372036854775807 + 1` | runtime error | integer overflow is an error |

There are no bitwise operators (`&`, `|`, `^`, `<<`, `>>`, `~`): `&` and `|` are syntax errors, since logic uses `and` / `or`. Import [`std.bits`](STDLIB.md#stdbits) instead: `bits.band(a, b)`, `bor`, `bxor`, `bnot`, `shl`, `shr` (arithmetic), `ushr` (logical), and `wrapping_add` / `wrapping_sub` / `wrapping_mul` for arithmetic that wraps around instead of stopping on overflow.

For exact integer division, import `std.math` and use `math.div(a, b)`.
With a positive divisor it rounds down: `math.div(-7, 3)` is `-3`.
In contrast, `int(a / b)`
converts a floating-point quotient by truncating toward zero and can lose
precision (for example, `int(9007199254740993 / 1)` gives `9007199254740992`).
Use `math.mod(a, b)` for the matching nonnegative remainder: both
`math.mod(-7, 3)` and `math.mod(-7, -3)` are `2`, while `-7 % 3` is `-1`.

### Joining

```
"ab" + "cd"        // "abcd"
[1, 2] + [3]       // [1, 2, 3]
"n = " + str(5)    // "n = 5";  "n = " + 5 is a check error: convert with str()
```

### Comparison

- `==` and `!=` compare deeply: `[1, [2]] == [1, [2]]` is `true`. Ints and floats compare by value (`1 == 1.0` is `true`), also inside arrays, tuples and enums (`[1] == [1.0]` is `true`). Comparing two **different** types (`1 == "1"`) is a check error, because it would always be false.
- `<` `<=` `>` `>=` work on numbers (int and float can be mixed) and on strings (alphabetical by Unicode code point).
- Chaining is not allowed: write `0 < x and x < 10`, not `0 < x < 10`.

### inf and NaN

Floats (and f32s) follow IEEE 754 everywhere, so a function gives the same answer inline and on the GPU:

- `1.0 / 0.0` is `inf`, `-1.0 / 0.0` is `-inf`; `0.0 / 0.0` and `5.0 % 0.0` are `NaN`. Only an **int** `/` or `%` by zero (`1 / 0`) is a runtime error.
- `sqrt(-1.0)` is `NaN`; `math.log(0.0)` is `-inf` and `math.log(-1.0)` is `NaN` (also `log2`, `log10`). Overflow gives `inf`: `2.0 * 1e308`, `exp(1000.0)`.
- `show` and `str` write `inf`, `-inf` and `NaN`, and `float(...)` / `f32(...)` read them back.
- `==` follows IEEE: `NaN` isn't equal to anything, itself included, also inside arrays (`[nan] == [nan]` is `false`). Every `<`, `<=`, `>`, `>=` with a `NaN` is `false`. Use `math.is_nan(x)` to test for one.
- `list.sort` and `sort_by` use a total order, so they never give an inconsistent result: `-inf` first, `inf` after every other number, and every `NaN` last. `math.clamp(nan, lo, hi)` is `NaN`.
- A float can't be a map key or set value (a check error), so a `NaN` key that could never be found again can't happen.
- `json.stringify` writes `inf` and `NaN` as `null`, as JavaScript does, because JSON can't hold them.

### Logic

- `and`, `or`, `not` (there is no `&&`, `||` or `!`).
- Operands must be `bool`. **There is no "truthiness"**: `if 1 { }` and `if xs { }` are check errors; write `x != 0` or `len(xs) > 0`.

---

## Blocks and `if`

A block `{ ... }` is a list of statements. **Its value is the value of its last statement**, if that statement is an expression; otherwise the block's value is `()`. This applies to `if` branches, bare blocks and lambda bodies. A `fn` body is the exception: functions return values only with `return`.

`if` is an **expression**:

```
let size = if n > 100 { "big" } else { "small" }

let grade = if score >= 90 { "A" }
else if score >= 80 { "B" }        // `else` may start on the next line
else { "C" }

if ready { show("go") }            // used as a statement
```

- The condition must be a `bool`. Braces are required; no parentheses around the condition.
- When the `if` is used as a value, **both branches must have the same type** (an int branch next to a float branch becomes a float), and it needs an `else`. A branch that always leaves with `return`, `break` or `continue` doesn't count: `if x > 10 { return 10 } else { x }` is fine, and so is `let y = if j == 2 { continue } else { j }` inside a loop.
- A bare block can also be an expression:
  ```
  let area = {
    let w = 3
    let h = 4
    w * h          // 12
  }
  ```

---

## Loops

```
while count < 10 {
  count = count + 1
}

for i in 0..5 { show(i) }            // 0 1 2 3 4
for x in [10, 20, 30] { show(x) }    // each element
for ch in "héllo" { show(ch) }       // each character
for (k, v) in {"a": 1} { show(k, v) } // a map's keys and values, unpacked
```

- `for` works over ranges, arrays and strings.
- The loop variable is a fresh immutable binding on each iteration.
- `for` loops over a **snapshot**: changing the array inside the loop doesn't change what the loop visits.
- `break` exits the innermost loop; `continue` skips to its next iteration. Using them outside a loop is a check error.

---

## Functions

```
fn add(a: int, b: int) -> int {
  return a + b
}

fn sign(x: int) -> int {
  if x < 0 { return -1 }        // `return` can leave early
  if x == 0 { return 0 }
  return 1
}

fn greet(name: str) {
  show("hi " + name)            // no `-> type`, no `return`: returns ()
}

fn apply(f: fn(int) -> int, x: int) -> int {
  return f(x)
}
```

- Declared with `fn`, **at the top level only** (use a lambda inside a function).
- **Every parameter needs a type.** Parameters are immutable; to modify one, copy it: `var n = n`.
- **Return types:** write `-> T`. If you leave it out, it is inferred from the `return` statements (or `()` if there are none).
- **Functions return values only with `return`.** Ending a function on a value without `return` is a check error:
  ```
  fn area(w: int, h: int) -> int {
    w * h        // error: `area` ends with a value but doesn't return it
  }
  ```
- A function with a return type must return on **every path**:
  ```
  fn sign(x: int) -> int {
    if x > 0 { return 1 }
    if x < 0 { return -1 }
  }              // error: `sign` must return an int on every path
  ```
  An `if`/`else` whose branches both return counts as returning, and so does a `match` whose arms all return.
- `return` works with any expression, including `if`: `return if n < 2 { n } else { fib(n - 1) + fib(n - 2) }`.
- Calling with the wrong number or types of arguments is a check error.
- Recursion works. More than 10,000 nested calls is a runtime "stack overflow" error.
- Functions are values: `let f = add`, `reduce(xs, max)`.

---

## Method syntax: `x.f(...)`

`x.f(a, b)` is another way to write `f(x, a, b)`: the value before the dot becomes the first argument. Calls read left to right and chain:

```
import std.list
import std.string

let xs = [3, 1, 2]
xs.len()                          // 3, the same as len(xs)
xs.sort().map((x) => x * 10)      // [10, 20, 30]
"a,b".split(",").join("-")        // "a-b"
```

Which `f` is called, in this order:

1. **A field holding a function.** If `p` is a struct with a field `f`, `p.f(x)` calls the function stored there.
2. **The module that defines the value's type**, if this file imports it: `std.list` for arrays, `std.string` for strings, `std.map` for maps, `std.mailbox` for mailboxes, `std.shared` for a `Shared`, and a module's own functions for its own structs and enums (with `import "geo"`, `p.dist(q)` calls `geo.dist(p, q)`). So `xs.slice(0, 2)` is `list.slice` and `s.slice(0, 2)` is `string.slice`.
3. **A function in scope:** a built-in (`len`, `push`, `map`, ...) or one of yours (after `fn inc(n: int) -> int`, `5.inc()` works).
4. **Another imported module that has it:** `parts.join(",")` finds `string.join`. If two imported modules have it, it's a check error; write the call in full.

Functions of a module this file doesn't import aren't found: `xs.sum()` needs `import std.list` (the error says so). A module's private functions can't be called as methods from outside it.

### Changing a value with a method

On its own line, a method call changes the value it's called on: `place.f(args)` means `place = f(place, args)`.

```
var xs = [3, 1]
xs.push(2)            // xs = push(xs, 2), so xs is [3, 1, 2]
xs.sort()             // xs = sort(xs), so xs is [1, 2, 3]

var p = Player { name: "ada", items: [] }
p.items.push(7)       // p.items = push(p.items, 7)
p.name.upper()        // p.name = upper(p.name)
grid[i].push(0)       // grid[i] = push(grid[i], 0)
```

- The place must be changeable: a `var`, or a field, element or map value of one. With `let xs = [1]`, `xs.push(2)` is a check error.
- An element's index can't call anything: variables, literals, fields, indexes and arithmetic work (`grid[i]`, `m["k"]`, `m[e.key].xs`, `grid[i + 1]`), but `grid[f(i)]` is a check error: put the index in a variable first.
- The function must return the same type as the value. `xs.len()` on its own line is an unused-value error, just like `len(xs)`.
- A function that returns nothing is simply called: `xs.report()`.
- It's as fast as `xs = push(xs, x)`: when nothing else holds the array, it grows in place.
- Used as a value, a method call changes nothing: `let ys = xs.push(4)` leaves `xs` as it was.

Only that place changes. Values are copied, never shared, so another variable or element that held the same array keeps the old one:

```
var a = [1]
let b = a
a.push(2)             // a is [1, 2]; b is still [1]
```

That's why Flock has no deep copy: `let b = a`, passing a value to a function or storing it in a struct always gives an independent value. (Under the hood the two share memory until one of them changes, so copying is cheap.)

---

## Lambdas

Anonymous functions, written with `=>`. **A lambda returns its last expression automatically**, so short lambdas stay short:

```
let double = (x) => x * 2
let add = (a, b) => a + b
let hello = () => "hello"
let describe = (x: int) => {      // parameter types are optional
  let kind = if x > 0 { "positive" } else { "not positive" }
  kind
}
```

- Parentheses around the parameters are always required.
- Parameter types are **inferred** from how the lambda is used: in `map(nums, (x) => x * 2)`, `x` is an `int` because `nums` is `[int]`. Write them (`(x: float) => ...`) when nothing else determines them.
- A `let`-bound lambda has **one** type once inferred: after `double(4)`, `double("a")` is a check error.
- Lambdas can be passed to and returned from functions:

```
fn make_adder(n: int) -> fn(int) -> int {
  return (x) => x + n
}
let add5 = make_adder(5)
show(add5(10))       // 15
```

### Captures are snapshots

A lambda captures a **copy of the values** it uses from around it. Changing the variable later doesn't affect the lambda, and the lambda can't assign to captured variables:

```
var k = 1
let f = (x) => x + k
k = 100
show(f(0))           // 1, not 100

var total = 0
let add = (x) => { total = total + x }   // check error: lambdas capture values, not variables
```

To accumulate, return the new value instead (or use `fold`).

---

## Structs

A struct groups named fields:

```
struct Point {
  x: float,
  y: float
}
struct Line { from: Point, to: Point, label: str }
```

- Declared at the top level; every field needs a type. Fields are separated by commas or new lines.
- Create one with a **struct literal**. Every field must be given, in any order (they are evaluated in the order written):
  ```
  let a = Point { x: 0.0, y: 0.0 }
  let b = Point { y: 4, x: 3 }          // ints become floats
  let line = Line { from: a, to: b, label: "diagonal" }
  ```
- Read fields with `.`: `line.to.x`. A missing or unknown field is a check error.
- Change fields of a struct held in a `var`. Like arrays, structs are **values**: changing a copy doesn't change the original.
  ```
  var p = a
  p.x = 10.0
  show(a.x, p.x)     // 0.0 10.0
  ```
- `==` compares all fields. `show` prints `Point { x: 3.0, y: 4.0 }`. `type_of(p)` is `"Point"`.
- Structs can contain arrays and other structs; arrays can contain structs (`[Point]`).

> In an `if`/`while`/`for` header, `name {` always starts the body, so wrap a struct literal there in parentheses: `if p == (Point { x: 0.0, y: 0.0 }) { ... }`.

---

## Tuples

A tuple groups a fixed number of values, each with its own type, without declaring a struct. It's the easy way for a function to return two things:

```
import std.math

fn divmod(a: int, b: int) -> (int, int) {
  return (math.div(a, b), math.mod(a, b))
}

let (q, r) = divmod(17, 5)       // unpacks: q = 3, r = 2
let t = (1, "one", 2.5)          // a (int, str, float)
show(t.0, t.1)                   // 1 one
show(t)                          // (1, "one", 2.5)
```

- **Writing one:** values in brackets, separated by commas: `(a, b)`. A tuple has **at least two** values; `(x)` is just `x` in brackets.
- **The type** is written the same way: `(int, str)`. `()` is the unit type ("no value"), and `()` is also its one value.
- **Reading a value:** `.0`, `.1`, ... by position: `t.0` is the first value. `pair.0.1` reads inside a nested tuple. Using a position the tuple doesn't have is a check error.
- **Unpacking:** `let (a, b) = t` gives each value a name in one go. It nests (`let (x, (y, z)) = ...`), `_` skips a value, and `var (a, b) = ...` makes the names reassignable. The tuple must have exactly as many values as there are names.
- **Changing one value** of a `var` tuple: `p.0 = 5` (like a struct field).
- **Comparing:** `==` compares value by value. `<` doesn't work on tuples.
- **In `match`:** a tuple pattern matches each value: `match (x, y) { (0, _) => ..., (_, true) => ..., _ => ... }`. The checker makes sure every combination is handled.
- Tuples work with generics (`fn flip[A, B](t: (A, B)) -> (B, A)`), go in arrays and enums (`Option[(int, str)]`), and can be sent to `pod[thread]` and `pod[isolated]`. Not to `pod[gpu]`.
- A `for` loop can unpack too: `for (name, age) in pairs { ... }`.

When the values have meanings worth naming, prefer a [struct](#structs): `p.x` reads better than `p.0`.

---

## Maps and sets

A **map** looks values up by key. A **set** holds values without duplicates.

```
var ages = {"bob": 31, "al": 40}     // a {str: int}
show(ages["bob"])                    // 31
ages["cy"] = 7                       // add a key, or replace its value (needs `var`)
show(get(ages, "zed"))               // None: `get` gives an Option
show(ages["zed"])                    // runtime error: the key "zed" isn't in this map

let seen = set(["a", "b", "a"])      // {"a", "b"}, a {str}
show(contains(seen, "a"))            // true
```

- **Writing a map:** `{key: value, ...}`, over several lines if you like. `{:}` is an empty map; it needs its type written somewhere, e.g. `let m: {str: int} = {:}`.
- **Making a set:** `set(xs)` from an array, range or string. There is no set literal, because `{x}` is already a block.
- **The types** are `{K: V}` and `{T}`.
- **Keys** (and set values) must be ints, strings, bools, or tuples of those, so a map can keep its keys in **sorted order**. Printing and looping go in that order, so the output is the same on every run and in every pod.
- **Reading:** `m[k]` is the value, and stops the program if `k` isn't there. `get(m, k)` gives `Some(value)` or `None` instead.
- **Changing:** `m[k] = v` on a `var` adds or replaces a key. The functions below make a new map or set and leave the original alone. Maps and sets are persistent trees: a copy shares almost everything with the original, so it is cheap, and the copy is safe to hand to any pod.
- **Looping:** `for (k, v) in m` visits each key with its value; `for x in s` visits each value. `map`, `filter`, `fold` and `len` work on them too (a map's elements are `(key, value)` tuples).
- **Comparing:** `==` is true when both have the same keys with equal values.
- Maps and sets go to `pod[thread]` and `pod[isolated]`, but not to `pod[gpu]`.

| Function | What it does |
|---|---|
| `get(m, k)` | `Some(value)` or `None` |
| `insert(m, k, v)` / `insert(s, x)` | a new map / set with that entry added (or replaced) |
| `remove(m, k)` / `remove(s, x)` | a new map / set without it |
| `contains(m, k)` / `contains(s, x)` | is the key / value there? (also works on arrays and strings) |
| `keys(m)`, `values(m)` | arrays, in key order |
| `len(m)`, `len(s)` | the number of entries |
| `union(a, b)`, `intersect(a, b)`, `difference(a, b)` | set operations |

Counting words, for example:

```
fn count(words: [str]) -> {str: int} {
  var m: {str: int} = {:}
  for w in words {
    m[w] = match get(m, w) { Some(n) => n + 1, None => 1 }
  }
  return m
}
show(count(["a", "b", "a"]))         // {"a": 2, "b": 1}
```

---

## Enums

A **struct** is one shape of data: every `Point` has an `x` and a `y`. An **enum** is a value that is *one of several shapes*. Each shape is a **variant**, and each variant can carry its own data:

```
enum Room {
  Rect { width: float, length: float },               // named fields, like a struct
  Circle(float),                                      // one unnamed value: the radius
  LShape { width: float, length: float, cutout: float },
  Hallway { length: float },
  Closet,                                             // no data at all
}
```

`Room` is one type. `Rect`, `Circle`, `LShape`, `Hallway` and `Closet` are not separate types: they are the ways to make a `Room`, so they can all go in one `[Room]` array or be passed to one `fn area(room: Room)`.

### Making enum values

Each variant name is how you build that variant. You give it the data its declaration asks for:

```
let kitchen = Rect { width: 4.0, length: 5.0 }    // named fields: written like a struct
let lobby = Circle(2.0)                           // unnamed values: written like a call
let storage = Closet                              // no data: just the name
let plan = [kitchen, lobby, storage]              // all three are Rooms
```

The data is checked like a function's arguments: `Circle("big")` is a type error, because `Circle` holds a `float`.

**Named or unnamed?** Both work, and you choose per variant:

- **Named fields** `Rect { width: float, length: float }` say what each value means, both when you build it and when you take it apart. Use them whenever a variant holds two or more values.
- **Unnamed values** `Circle(float)` are shorter. They suit a variant with one obvious value (and `Some(x)`, `Ok(v)`, `Err(msg)`). With several unnamed values, their meaning comes only from their order: in `Rect(float, float)`, nothing says which float is the width, which is easy to mix up.

### Full names

A variant's name can't also be the name of a struct, a function, a built-in function (`min`, `len`, ...), or a variable, parameter or loop variable, since one would hide the other.

If two enums have a variant with the same name (`Room.Closet` and `Furniture.Closet`), a bare `Closet` is a check error that asks which one you mean. (Not in a pattern: there, it's the one of the value being matched.) Write `Enum.Variant` to say which: `Room.Closet`, `Room.Circle(2.0)`, `Room.Rect { width: 4.0, length: 5.0 }`. The full name always works, even when the bare one would too. The same goes for `module.Closet` when two enums of that module have it.

A variant of another module's enum needs the module's name, also in a pattern: `Err(mailbox.Full)`. `Err(Full)` is a check error there, not a new variable called `Full`.

### Printing and comparing

- `show` prints a variant the way you'd write it: `Circle(2.0)`, `Rect { width: 4.0, length: 5.0 }`, `Closet`. `type_of` gives the enum's name: `"Room"`.
- `==` is true when both are the same variant holding equal data: `Circle(1.0) == Circle(1.0)` is `true`, `Circle(1.0) == Closet` is `false`.
- Enums can hold arrays, structs and other enums, including themselves: `enum Tree { Leaf(int), Node(Tree, Tree) }`.
- Building a variant isn't a function call, so it can't run in a pod: `pod[thread] Some(3)` is an error.
- Enum values can be passed to and returned from `pod[thread]` and `pod[isolated]` calls. `pod[gpu]` functions only take `f32` and `[f32]`, so not enums.

An enum's data can't be read with `.` (`lobby.radius` is an error): to get at it, use `match`.

---

## `match`

`match` looks at a value, picks the first **arm** whose **pattern** fits it, and gives that arm's result:

```
fn floor_area(room: Room) -> float {
  return match room {
    Rect { width, length } => width * length,
    Circle(r) => 3.14159 * r * r,
    LShape { width, length, cutout } => {
      let full = width * length
      full - cutout * cutout        // a block's last line is the arm's result
    },
    Hallway { length } => 1.2 * length,
    Closet => 0.0,
  }
}
```

Each arm is `pattern => result`. The result is any expression, or a `{ ... }` block whose last line is the result (like an `if` branch). Arms are separated by commas or new lines.

An arm can also leave instead of giving a result: `break`, `continue` or `return` (with or without a value) can be written as the arm, without braces. Such an arm doesn't count when the arms' types are compared, which makes it easy to unwrap an `Option` or loop over input:

```
import std.io

while true {
  let line = match io.read_line() { Some(l) => l, None => break }
  show(line)
}
```

When the `match` is used as a value, **every arm must give the same type**. As with `if`, int arms next to a float arm (or where a float is expected) become floats: `match b { true => 1, false => 2.5 }` is a float.

### Where the names in a pattern come from

A pattern like `Circle(r)` does two things: it asks "is this value a `Circle`?", and if so, it **unpacks** the data stored inside and gives it a name for that arm.

```
let lobby = Circle(2.0)        // 2.0 is stored inside the value

match lobby {
  Circle(r) => ...             // this arm runs, with r = 2.0
  ...
}
```

So `r` is not a special word and not the whole value: it's the value that went in at `Circle(2.0)`, coming back out. You pick the name; `Circle(radius)` means the same thing. The whole value is still `lobby`.

**With several values**, it depends on how the variant was declared:

- **Named fields** are unpacked **by name**, in any order: `Rect { width, length }` gives you `width` and `length`. Use `width: w` to pick a different name, and end with `..` to skip fields you don't need: `LShape { cutout, .. }`.
- **Unnamed values** are unpacked **by position**: with `enum Labelled { Two(int, str) }`, the pattern `Two(n, label)` puts the first value in `n` and the second in `label`, because that's the order the declaration lists them.

```
match room {
  Rect { width: w, length: l } => w * l,     // renamed
  LShape { cutout, .. } => cutout,           // just one field
  Circle(_) => 0.0,                          // `_`: there's a value, but I don't need it
  _ => 0.0,                                  // `_` alone: any other value
}
```

These names exist only inside their arm, and they are ordinary `let`s: they can't be reassigned. Each name can appear only once in a pattern: `Two(a, a)` is an error (write `Two(a, b)`, or `_` for a value you skip).

### Every case must be handled

The checker makes sure every possible value fits some arm:

```
error[check]: this `match` doesn't handle `Closet` (add an arm for it, or `_ => ...` at the end for everything else)
```

- An arm that can never run is an error too: one after `_ => ...`, or one whose values the arms before it already handle. In `match o { Some(_) => 1, Some(2) => 2, None => 3 }`, the `Some(2)` arm is an error because `Some(_)` already takes every `Some`.
- This goes inside patterns: `Some(Circle(r)) => ...` doesn't cover a `Some` holding a `Rect`, and the error says `Some(Rect { .. })` isn't handled.
- Arms with an `if` guard (below) don't count as handling anything, because the guard might be false.

### Matching plain values

Patterns can also be plain values, with no enum involved:

```
fn describe(code: int) -> str {
  return match code {
    200 => "OK",
    201 | 204 => "OK, no content",       // `|`: any of these
    404 => "not found",
    400..500 => "client error",          // a range: 400 up to 499
    500..600 => "server error",
    _ => "unknown status",               // everything else
  }
}
```

| Pattern | Matches |
|---|---|
| `3`, `-1`, `"en"`, `true` | that exact `int`, `str` or `bool` |
| `400..500` | an `int` in the range (the end is excluded) |
| `a \| b \| c` | any of them; these can't name values |
| `n` | anything, and names it `n` |
| `_` | anything, without naming it |
| `Circle(r)`, `Rect { width, .. }`, `Closet`, `Room.Closet` | that variant, unpacking its data |
| `Some(Circle(r))` | patterns inside patterns |

- **Order:** arms are tried from the top, so write `404 => ...` before `400..500 => ...`.
- **Ints and strings** have too many values to list, so a `match` on them needs a `_` (or a name) arm at the end. A `match` on a `bool` needs `true` and `false`, or `_`.
- **Floats** can't be matched exactly; use `if` with `<` and `>`.

### Guards

`pattern if condition => result` runs the arm only when the condition is true too. The names from the pattern can be used in the condition:

```
match n {
  0 => "zero",
  x if x < 0 => "negative",
  _ => "positive",
}
```

A guard can use brackets like any condition: `x if (x > 10 or x < -10) and big => ...`.

### `match` as a statement

When its result isn't used, a `match` can just do things in each arm:

```
match light {
  Red => show("stop"),
  Green => { count = count + 1 },
  _ => {},
}
```

### Pods in arms

An arm is an ordinary expression, so it runs on the current thread unless it starts a pod. Any arm can start one:

```
match shape {
  Circle(r) => r * r * 3.14,                                 // same thread
  Mesh(triangles) => float(await pod[gpu] mesh_area(triangles)),   // on the GPU
}
```

Placement still lives on a call, so to run an arm's work elsewhere, put it in a function and run that with `pod[...]`.

---

## Option and Result

Two enums are built in, because so many functions need them:

```
enum Option[T] { Some(T), None }          // a value, or nothing
enum Result[T, E] { Ok(T), Err(E) }       // a value, or an error explaining what went wrong
```

Use `Option` when "no answer" is normal (looking something up), and `Result` when something can fail and the caller should know why:

```
fn index_of(xs: [str], x: str) -> Option[int] {
  for i in 0..len(xs) {
    if xs[i] == x { return Some(i) }
  }
  return None
}

fn parse_age(s: str) -> Result[int, str] {
  if len(s) == 0 { return Err("empty") }
  return Ok(int(s))
}

match parse_age(input) {
  Ok(age) => show("age", age),
  Err(why) => show("couldn't read the age:", why),
}
```

### `?`: pass the problem on

Inside a function that returns a `Result`, `expr?` takes the value out of an `Ok(...)`, or **returns the `Err` right away**:

```
fn older(a: str, b: str) -> Result[int, str] {
  let x = parse_age(a)?          // if this is Err("empty"), older returns Err("empty") here
  let y = parse_age(b)?
  return Ok(if x > y { x } else { y })
}
```

`?` works the same on an `Option` inside a function that returns an `Option`: it takes the value out of `Some(...)`, or returns `None`. The function's own return type must be the same kind: `?` on a `Result[int, str]` needs a function that returns some `Result[..., str]`. In a lambda, `?` returns from the lambda.

A check that either passes or fails returns `Result[(), str]`. Succeed with `Ok(())`, where `()` is the unit value:

```
fn validate(n: int) -> Result[(), str] {
  if n < 0 { return Err("negative") }
  return Ok(())
}

fn check_all(xs: [int]) -> Result[(), str] {
  for x in xs { validate(x)? }
  return Ok(())
}
```

---

## Generics

A function, struct or enum can take **type parameters** in `[...]`. That way one definition works for every type:

```
fn first[T](xs: [T]) -> Option[T] {
  if len(xs) == 0 { return None }
  return Some(xs[0])
}

struct Pair[A, B] { first: A, second: B }

fn swap[A, B](p: Pair[A, B]) -> Pair[B, A] {
  return Pair { first: p.second, second: p.first }
}

show(first([3, 4]), first(["a"]))                 // Some(3) Some("a")
let p = Pair { first: 1, second: "one" }          // a Pair[int, str]
show(swap(p), type_of(swap(p)))                   // Pair { first: "one", second: 1 } Pair[str, int]
```

- **Types are worked out at each use**: `first([3, 4])` uses `T = int`, and `first(["a"])` uses `T = str`. You don't write them at the call.
- **In type annotations**, a generic struct or enum needs its type arguments: `let p: Pair[int, str] = ...`, `fn f(o: Option[int])`.
- **A generic function writes its return type** (`-> T`, `-> Option[T]`): it isn't inferred, because each use needs its own copy of it. Without one, the function returns `()`.
- **Where the type is known**, it decides the type arguments: `fn f() -> Option[float] { return Some(3) }` makes `Some(3.0)`, as `let x: float = 3` makes `3.0`.
- **Bounds:** `fn twice[T: num](x: T)` only accepts numbers for `T`, and `[T: ord]` numbers or strings (things `<` works on). Calling it with anything else is a check error. Inside the function, `T` is still treated as any type.
- **Type parameter names are new names**: `fn f[int](x: int)` is an error, since `int` already means the built-in type.
- **Inside a generic function**, `T` can be any type, so it only allows what every type supports: passing it around, `==`, and putting it in arrays, structs and enums. `a + b` on two `T`s is a check error, because `T` might be a `str` or a `bool`.

---

## Type inference and conversions

You write types on **function parameters**, **struct fields** and **enum variants**. Everywhere else they are inferred:

```
let n = 3                          // int
let xs = map(0..5, (i) => i * 1.5) // [float]
var names = []                     // [_] until used...
names = push(names, "Ada")         // ...now [str]
```

The only automatic conversion is **int → float**, where a float is expected:

```
let r: float = 3                   // 3.0
fn half(x: float) -> float { return x / 2 }
half(5)                            // 2.5 (5 becomes 5.0)
[1, 2.5]                           // [1.0, 2.5]
Point { x: 1, y: 2 }               // fields become 1.0, 2.0
```

Float → int is never automatic: use `int(x)`, which drops the fraction. Anything else (e.g. str ↔ int) needs `str(x)`, `int(s)` or `float(s)`.

### f32: 32-bit floats

`f32` is a separate, explicit type for 32-bit floats, the precision GPUs use. Code written with `f32` computes in 32 bits everywhere, inline too, so a function gives (almost) the same result on the CPU and on the GPU.

```
let x: f32 = 0.1                 // number literals become f32 where an f32 is expected
let y = f32(2)                   // or convert explicitly
let xs: [f32] = [1, 2.5, 3]
show(x * 2.0, -x, sqrt(y))       // 0.2 -0.1 1.4142135 (literals next to an f32 become f32)
show(float(x))                   // 0.10000000149011612: widening shows the f32's real value
```

- `f32` only mixes with `f32`: `x + 1.5` is fine (a literal), but adding an `f32` and a `float` *variable* is a check error asking you to convert one side with `f32(...)` or `float(...)`.
- `abs`, `sqrt`, `exp`, `pow`, `min`, `max` keep `f32` as `f32`; `int(x)`, `float(x)` and `str(x)` convert it.

---

## Unused values

A statement that computes a value and throws it away is a **check error**, unless the value is `()`. This catches two common bugs:

```
let total = 10
            - 3        // error: this line is a separate statement (-3), and its value is unused

var scores = [90, 85]
push(scores, 70)       // error: the result of `push` is unused; it returns a new array
                       //        (did you mean `scores = push(scores, ...)`?)
scores.push(70)        // fine: on its own line, a method call changes `scores`
```

Values that are used are fine: assigned, passed, returned, or the last expression of a lambda / `if` / block whose value is used. To throw a value away on purpose, write `let _ = expr`.

---

## Pods: running calls on other threads and processes

Any function call can run somewhere else. You choose where **at the call site**; the function itself doesn't change:

```
let r = work(x)                  // a normal call: runs here, on this thread
let f = pod[thread] work(x)      // runs on another thread; `f` is a Future[int]
let g = pod[isolated] work(x)    // runs in a separate process
show(await f, await g)           // wait for them and get the ints
```

| Placement | Runs | Cost to start | If it crashes |
|---|---|---|---|
| `f(x)` | here | none | the program stops |
| `pod[thread] f(x)` | on another thread, same process | ~0.01 ms | the program stops (`exit()` ends the whole process) |
| `pod[isolated] f(x)` | in another process | a few ms for the first, well under 1 ms after that, plus copying the arguments | only the pod stops; `await` gets an error |
| `pod[gpu] f(x)` | on the GPU | kernels are compiled once per program; data is copied to and from the GPU (an `[f32]` as plain numbers, without converting each element) | `await` gets an error |

- `pod[thread] callee(args)` / `pod[isolated] callee(args)` start the call and immediately return a **future** (`Future[T]`, where `T` is what the call returns). The current code keeps running.
- `await future` waits until the pod has finished and gives its result. Awaiting the same future again gives the same value without waiting.
- Futures are ordinary values: store them in arrays, pass them to functions (`fn wait_for(f: Future[int]) -> int`), await them later or inside a lambda.
- Any call works: named functions, lambdas (`pod[thread] ((x) => x * 2)(5)`), built-ins. Pods can start their own pods.
- `pod[gpu]` runs a function on the GPU; see [GPU pods](#gpu-pods-podgpu).

### Splitting work

```
import std.math

fn work(a: int, b: int) -> int { ... }

let size = math.div(n, 4)
let jobs = map(0..4, (p) => pod[thread] work(p * size, (p + 1) * size))
let total = fold(jobs, 0, (acc, job) => acc + await job)
```

All four pods run at the same time, so on a machine with 4+ cores this is up to ~4× faster than `work(0, n)`. See `examples/phase3/parallel_sum.flk`.

How to split:

- For an array, `pods.pmap(xs, f)` from [`std.pods`](STDLIB.md) does it for you, with one part per core.
- When some parts take longer than others, use more parts than cores: a thread that is done takes the next one.
- Starting and awaiting a pod costs a few µs, so thousands of pods are fine if each does more work than that. For tiny pieces of work, put many in one pod.

`flock bench examples/phase8/pods.flk` compares some of these.

### Pods get snapshots

The arguments are evaluated **when the pod starts**, and the pod gets its own copy. Changing a variable afterwards can't affect the pod, and the pod can't change anything of the caller's: what it works out comes back as its result. (Only a [mailbox](#mailboxes-pods-that-talk) or a [`Shared`](#shared-values) is the same one on both sides.)

```
var data = [1, 2, 3]
let job = pod[thread] sum(data)
data[0] = 1000                     // the pod still sees [1, 2, 3]
show(await job)                    // 6
```

That is why pods can't have data races, and why a call gives **the same result** whether it runs as a normal call or in a pod. Copies are cheap: nothing is actually copied unless someone modifies it.

### Errors in pods

A runtime error inside a pod is reported at the `await`, pointing at the line **inside the pod** that failed, with a note saying which pod it was:

```
error[runtime]: division by zero
 --> examples/phase3/thread_error.flk:5:16
  |
5 |   return total / len(xs)
  |                ^
  = note: this happened inside `pod[thread]` #2 (`average`), started at line 10 and awaited at line 12
```

### Unawaited pods

A pod whose result is never used is a check error, because its result (and any error) would be lost:

```
pod[thread] work()          // error: the result of this `pod[thread]` is never awaited
let _ = pod[thread] work()  // ok: run it in the background on purpose
```

The program waits for all background pods to finish before it exits, even when the main program stopped with an error, so their output isn't lost. If a background pod fails, the program prints a warning saying which pod failed and where. (A pod that another pod awaits isn't reported.)

### Isolated pods: a separate process

`pod[isolated]` runs the call in another process of the `flock` program. Use it for work that might crash or misbehave (a flaky device driver, untrusted input, code that calls `exit`) without risking the rest of the program:

```
fn flaky_sensor(reading: int) -> int {
  if reading < 0 { exit(1) }       // ends this process: only the pod
  return reading * 2
}

for r in [4, -1, 7] {
  show(await pod[isolated] flaky_sensor(r) else 0)    // 8, 0, 14
}
```

- **Everything is copied** into the new process and the result is copied back: numbers, strings, arrays, structs, ranges, and functions. An array of numbers is sent as one block, so even a large one is quick. A lambda travels with the values it captured. Top-level `let` constants are copied too, but only those the call can use: the ones named in the function, in the functions it calls, and in any function inside its arguments, inside a lambda's captured values or inside those constants. So a big constant slows down only the pods that use it. The rules are the same as for `pod[thread]`, so the result is the same; only where it runs differs.
- **Processes are used again:** when a call ends, its process waits for the next one, so only the first call pays for starting it and checking the program. It runs one call at a time; calls at the same time each get a process of their own. Nothing of a call is left for the next one, and a constant is copied to each process once. At most one waiting process per core is kept, with at most 64 MB of constants in all of them together (a single one can keep more), and none after a call with more than 64 MB of arguments and result. Processes started by an isolated pod for its own isolated pods end with that call.
- **Futures can't cross** into or out of an isolated pod, because they belong to the process that started them. Await the future first and pass the value. This is checked in two ways:
  - **By type, before the program runs**, for the arguments and the result of a call to a function: if the type can hold a future anywhere inside (in an array, tuple, struct field, enum variant or type argument), it's a check error, even when the value holds none right now. A struct with an `Option[Future[int]]` field can't be sent even while the field is `None`, and a `[Future[int]]` can't be sent even when it's empty.
  - **By value, while it runs**, for everything else: the arguments of a built-in like `len`, the values a lambda captured, and top-level constants. These fail only if a future is really there, with a runtime error that says so. So `await pod[isolated] len(fs)` with an empty `fs: [Future[int]]` runs.
- **Mailboxes and shared values can't cross** either, checked in the same two ways: use `pod[thread]`.
- **Size:** the arguments of one call can take up to 4 GB, and so can the constants it uses, what the function captured, and the result. More is an error that says which one is too big.
- **Output** from `show` inside the pod appears in the program's output as usual.
- **Crashes:** if the pod's process ends without a result (it called `exit`, ran out of stack, or was killed), `await` gets an error such as `the isolated pod's process ended without a result: it exited with code 1`, and the program keeps running. The next call gets another process. With `pod[thread]`, the same `exit` would end the whole program.
- Isolated pods can start their own pods (threads or more processes). They also work in the REPL.
- If the program itself is killed or crashes, its isolated pods notice and stop too; they don't keep running in the background.
- `pod_id()` returns the process id: different inside an isolated pod, the same as the main program inside a thread pod. Two isolated pods, one after the other, can have the same one.

See `examples/phase4/`: `two_pods.flk`, `crash.flk` and `heavy.flk` (4 thread pods vs 4 isolated pods).

### When a pod fails: `await f else value`

`await f` stops the program with the pod's error (see below). To recover instead, give a fallback:

```
let reading = await pod[isolated] read_sensor() else 0
let name = await pod[thread] lookup(id) else "unknown"
```

- The fallback is used if the pod had a runtime error or crashed; otherwise it's the pod's result. It must have the same type as the result (an int fallback for a float result becomes a float).
- `else` takes one simple value or call. For a bigger expression, use parentheses: `(await f else 0) + 1`, or `await f else (a + b)`.

### Passing a future to a pod

A pod call can take a future where the function takes a value. The pod waits for it; the caller doesn't:

```
let a = pod[thread] load(1)
let b = pod[thread] load(2)
let c = pod[thread] combine(a, b)     // doesn't wait here: runs once a and b are ready
show(await c)
```

This lets you queue a whole chain of work and wait once, at the end. Rules:

- Only `pod[...]` calls of functions do this. A plain call still needs the value: `combine(a, b)` with futures is a type error ("did you forget `await`?"). So does a pod that calls a built-in directly (`pod[thread] map(fut, f)`): put the call in a function, or `await` first.
- If a future argument fails, the pod fails with that error (and a note saying which pod it was waiting for), so `await c else fallback` still works.
- The original futures can still be awaited.
- A function whose parameter is declared as a `Future[...]` gets the future itself.
- Between GPU pods, the value never leaves the GPU (see [Chaining GPU pods](#chaining-gpu-pods)).

### Mailboxes: pods that talk

A pod normally gets its arguments at the start and gives its result at the end. A **mailbox** passes messages between pods while they run:

```
import std.mailbox

fn load(box: Mailbox[str]) {
  for i in 1..4 { box.send("image {i}") }
  box.close()                              // nothing more will come
}

let box: Mailbox[str] = mailbox.new(100)   // room for 100 messages
let loader = pod[thread] load(box)
for image in box { show("got {image}") }   // ends when the mailbox is closed and empty
await loader
```

- **`send` waits while the mailbox is full**, so a fast sender can't fill the memory. Sending to a closed mailbox is an error.
- **`for x in box` waits for each message** and ends when the mailbox is closed and empty. `box.recv()` takes a single one: `Some(x)`, or `None` at the end. A pod that waits uses no CPU, and other pods run meanwhile. `break` leaves the other messages in the mailbox.
- **A message is read once.** With several readers, each message goes to one of them. If that reader fails, its message is gone.
- **Order:** messages from one sender arrive in the order they were sent.
- **A message is a copy**, like every value: changing an array after sending it doesn't change the message. The mailbox itself is different: a copy of it (an argument, a struct field) is the same mailbox. `==` asks if two are the same one. (One whose messages lead back to itself is never freed.)
- **For several kinds of messages**, use an enum: `Mailbox[Event]`. To get an answer, send a mailbox for it along.
- **Only `pod[thread]` and the main program** can use a mailbox. An isolated pod runs in another process, and GPU code can't wait.

`try_send` and `try_recv` never wait. Both give a `Result`, so a program can't overlook that nothing was sent (an unused `Result` is a check error):

```
match box.try_send(frame) {
  Ok(_) => show("sent")
  Err(e) => show("skipped: {e}")           // Full or Closed
}
let _ = box.try_send(frame)                // skip it on purpose

while playing {
  match box.try_recv() {
    Ok(m) => handle(m)
    Err(mailbox.Empty) => {}               // nothing yet
    Err(mailbox.Closed) => { playing = false }
  }
  draw()                                   // something else to do meanwhile
}
```

With nothing else to do, wait instead: a loop around `try_recv` keeps a core busy.

**When a program gets stuck.** With mailboxes, pods can end up waiting for each other, or for a sender that failed before it closed the mailbox. When the main program and every pod wait for a message or for another pod, nothing can happen any more, and the whole program stops with an error that says who waits for what:

```
error[runtime]: the program is stuck: everything is waiting, and nothing is left to wake it
 --> sum.flk:9:10
  |
9 | for n in box { sum = sum + n }
  |          ^^^
  = note: the main program waits for a message (line 9)
  = note: pod #1 (`produce`) has failed: index 3 is out of bounds (length is 3) (line 3)
```

- This is also how a program ends when a pod is still waiting for messages after the main program is done: close the mailbox when nothing more will come.
- `await f else value` doesn't catch it: the program ends.
- Flock can't see that some pods are stuck while another one still computes, sleeps or waits for input: that one could still send a message.
- A future can go through a mailbox (or a [`Shared`](#shared-values)) too, so a pod can get its own. Waiting for itself, directly or through other pods, is an error right away, also while other pods run.

**GPU pods** can't use a mailbox themselves, but thread pods can pass their futures along. The data stays on the GPU:

```
let box: Mailbox[Future[[f32]]] = mailbox.new(4)
let p = pod[thread] first_stage(box)       // box.send(pod[gpu] blur(frame))
for blurred in box { show(await pod[gpu] edges(blurred)) }
```

See [`std.mailbox`](STDLIB.md#stdmailbox) for the functions, and `examples/phase9/`: `pipeline.flk` and `gpu_pipeline.flk`.

### Shared values

Pods get copies, so they can't change each other's data. When several pods really must change the same value (a counter, a cache, a progress number), put it in a `Shared`:

```
import std.shared

let hits = shared.new(0)
fn visit(hits: Shared[int]) { hits.update((n) => n + 1) }

let pods = map(0..100, (i) => pod[thread] visit(hits))
for p in pods { await p }
show(hits.read())                // 100: no update gets lost
```

- **`update` changes the value with a function.** One update runs at a time, and the others wait. Flock takes and releases the lock, so a program can't forget to. `update_get` does the same and gives the new value.
- **`read` gives a copy.** It never waits: while an update runs, it gives the value from before it. Changing the copy doesn't change the shared value.
- **The value can have any type**, also a struct. To change two things together, put them in one struct.
- **If an update fails**, the value stays as it was. That's why adding to a big array in a `Shared` copies the array each time (about 75 µs for 100,000 ints). To add many items, add them all in one update: only the first one copies.
- **An update can't wait for other pods**, since they may be waiting for it: no `await`, no new pods, no mailbox and no other `Shared` inside. The checker finds this where the code shows it, otherwise it's a runtime error. So updates can never block each other forever.
- **Only `pod[thread]` and the main program** can use one. `==` asks if two are the same `Shared`.

Do the change inside the function. Between a `read` and an `update`, another pod can change the value:

```
let n = hits.read()
hits.update((_) => n + 1)        // wrong: loses the updates since the read
hits.update((n) => n + 1)        // right
```

See [`std.shared`](STDLIB.md#stdshared), and `examples/phase9/counter.flk`.

### Seeing what happens

- `thread_id()` returns `0` in the main program and the pod's number inside a pod.
- `pod_id()` returns the operating-system process id.
- `clock()` returns the seconds since the program started, for timing.
- `flock run --trace file.flk` logs every pod as it starts, finishes and is awaited, with timestamps, to stderr. For an isolated pod it also says how many bytes of values it was sent. (`--trace` only works with `flock run`.)

### Under the hood

**Thread pods:** a started pod waits in a queue, and a few threads (one per core) run what's in it. `await` of a pod that hasn't started runs it right there, on the waiting thread. A pod that has to wait for something else (a pod that is already running, `time.sleep`, input, files, an isolated pod, the GPU) doesn't hold up the others: another thread runs in its place meanwhile. Neither does one that computes for a long time: when no pod could start for about 10 ms, more threads join in (up to 1,000 that compute like that). One that takes futures as arguments isn't started until they're ready. So thousands of small pods are fine, and so are pods that wait for each other. A pod can recurse as deep as the main program, wherever it runs. A loop that starts pods faster than they run waits for them: the main program while 256 haven't finished, a pod for a moment while 10,000 haven't. Pods that have used a [mailbox](#mailboxes-pods-that-talk) or a [`Shared`](#shared-values) can be waiting for something the main program does later. So they don't count for the 256, but while there are that many, the main program can still pause for up to 20 ms. It also goes on when all the other pods wait, or when none has started or finished for a second. Each pod that waits holds a thread, and there are at most 10,000: past that, pods wait in the queue until one ends. For testing or tuning, the environment variable `FLOCK_POD_THREADS` sets how many threads run pods, before others join in for pods that wait or take long. Shared values use atomic reference counts (`Arc`), which makes single-threaded code about 10% slower than in Phase 2.

**Isolated pods:** the program starts itself again as `flock __worker`, sends it the program's source, the call, its arguments and the constants it can use as bytes on its stdin, and reads output lines and the result back from its stdout. For the next call, it only sends what that process doesn't have yet. The worker checks the same source, so every function, lambda and struct has the same number in both processes; that's how code is "sent": by number, with a lambda's captured values. A pod that never sends a result has crashed.

---

## GPU pods: `pod[gpu]`

`pod[gpu] f(args)` runs a function on the GPU and returns a future, like any pod:

```
fn saxpy(a: f32, xs: [f32], ys: [f32]) -> [f32] {
  return zip_with(xs, ys, (x, y) => a * x + y)
}

let on_gpu = await pod[gpu] saxpy(f32(2), xs, ys)
show(on_gpu == saxpy(f32(2), xs, ys))           // true: the same function runs inline too
```

It works on **any GPU** (NVIDIA, AMD, Intel, Apple) through `wgpu`, which uses Vulkan, Metal, DirectX 12 or OpenGL, whichever the machine has. `flock gpus` shows what Flock found and which device it uses.

### What a GPU function can contain

A function run with `pod[gpu]` is compiled to GPU code, so it has to stay within what GPUs do well. The checker verifies this **before the program runs**. Anything else is a check error pointing at the line, with a note naming the `pod[gpu]` call:

| Allowed | Not allowed (yet) |
|---|---|
| Parameters of type `f32` and `[f32]`; returns `f32` or `[f32]` | `int`, `float`, `bool`, `str`, structs, other array types |
| `let` bindings and a final `return` | `var`, assignment, loops, more than one `return` |
| `map(xs, f)`, `zip_with(xs, ys, f)` | indexing `xs[i]`, array literals, `filter`, `fold`, `push` |
| `reduce(xs, f)` with `+`, `*`, `max` or `min`: `reduce(xs, (a, b) => a + b)`, `reduce(xs, max)` | other reductions (e.g. `a - b`) |
| Inside a `map`/`zip_with` lambda: f32 arithmetic, comparisons, `and`/`or`/`not`, `if ... else ...`, `sqrt` `exp` `abs` `pow` `min` `max`, `let`s, the function's scalar parameters and reduction results, `f32(len(xs))` | a `map` or `reduce` inside a lambda, using a whole array inside a lambda |
| Calling functions declared with `fn` that take and return `f32` or `bool` values, and passing them to `map` / `zip_with` (see [Calling functions](#calling-functions)) | recursive functions, functions with effects, functions on arrays, lambdas stored in variables |
| `f32(len(xs))` for an array's length | `show` ("a GPU can't print"), starting pods |

```
fn softmax(x: [f32]) -> [f32] {
  let m = reduce(x, max)                 // kernel 1: reduce
  let e = map(x, (v) => exp(v - m))      // kernel 2: one GPU thread per element
  let s = reduce(e, (a, b) => a + b)     // kernel 3
  return map(e, (v) => v / s)            // kernel 4
}
```

`flock gpu-plan file.flk` prints this split for every `pod[gpu]` function in a program (`--wgsl` adds the generated shader code). Steps that feed one another are combined into one kernel (see [Fused kernels](#fused-kernels)).

### Calling functions

GPU code can call other functions declared with `fn`, so an activation or a distance function is written once and used in many kernels:

```
fn relu(x: f32) -> f32 { return if x > 0.0 { x } else { 0.0 } }
fn scale(x: f32, k: f32) -> f32 { return relu(x) * k }

fn layer(xs: [f32]) -> [f32] { return map(xs, (x) => scale(x, 2.0)) }
fn clip(xs: [f32]) -> [f32] { return map(xs, relu) }      // passed directly
let on_gpu = await pod[gpu] layer(xs)
show(on_gpu == layer(xs))                                   // true
```

A function called from GPU code must:

- take and return single `f32` or `bool` values (no arrays, `int`, `float` or structs);
- only compute: no `show`, files, time or randomness, directly or through the functions it calls;
- not be recursive, directly or through other functions;
- follow the rules of a `map` lambda: a list of `let`s and a final `return`, with arithmetic, comparisons, `if ... else ...`, the math built-ins and calls to other such functions. It sees only its own parameters.

Each one becomes one GPU function (in WGSL) that the kernels call, compiled once per `pod[gpu]` function however many times it's called. `flock gpu-plan` lists them (`calls: relu, scale`). Inline, the same functions run on the CPU, so the result is the same either way. A function passed directly, `map(xs, relu)` or `zip_with(xs, ys, add)`, works like the lambda `(x) => relu(x)`; `reduce` still takes only `+`, `*`, `max` or `min`.

### Results and rounding

The same function gives the same answer inline and on the GPU, **within f32 rounding**. Simple arithmetic usually matches exactly. On `[f32]`, `reduce(xs, (a, b) => a + b)`, `reduce(xs, (a, b) => a * b)` (either argument order), `list.sum(xs)` and `list.product(xs)` add in the same tree as the GPU (pairs within blocks of 256, then the block results), inline too, so they match it exactly and stay accurate on large arrays. Other reducers, including a named function such as `reduce(xs, add)`, combine one by one. Like the GPU, the tree starts from 0 (or 1), so the sum of `[f32(-0.0)]` is `0.0`. `exp` and `sqrt` can differ in the last digits, because GPUs implement them slightly differently. Compare with a tolerance when that matters:

```
let diff = reduce(zip_with(inline, on_gpu, (a, b) => abs(a - b)), max)
show(diff < 0.000001)
```

Division by zero and `sqrt` of a negative number give infinity or NaN both inline and on the GPU (see [inf and NaN](#inf-and-nan)). (`pow` matches inline, including a negative base: `pow(-3, 2)` is 9 on both.)

If the GPU itself reports a problem (it runs out of memory, or the driver rejects the work), that is an error at `await` like any other pod error, and `else` recovers from it.

### Choosing a GPU

`flock gpus` lists each card once, with a number for every graphics API that can reach it:

```
NVIDIA GeForce RTX 3080 Ti — discrete GPU
   1  Vulkan  <- pod[gpu]
   2  DX12
   3  OpenGL
Microsoft Basic Render Driver — software (runs on the CPU)
   4  DX12

pod[gpu] uses: #1 NVIDIA GeForce RTX 3080 Ti through Vulkan
```

By default `pod[gpu]` uses the best one that works: real GPUs before software ones, and Vulkan or Metal before DX12 and OpenGL. To pick another, set `FLOCK_GPU` before running:

| `FLOCK_GPU=` | Uses |
|---|---|
| `2` | entry 2 of `flock gpus` |
| `vulkan`, `metal`, `dx12` or `gl` | the best GPU through that API |
| part of a name, any case: `nvidia`, `basic` | the best GPU whose name contains it |
| `off` (or `0`) | no GPU at all (see below) |

```
set FLOCK_GPU=basic          (Windows cmd; PowerShell: $env:FLOCK_GPU="basic"; macOS/Linux: export FLOCK_GPU=basic)
flock gpus                   the arrow shows the entry pod[gpu] will use
flock run bench.flk
```

A value that matches nothing (`FLOCK_GPU=amd` on a machine without one, or a number past the end of the list) is an error at `await`, just like having no GPU.

### When there's no GPU

If no usable GPU is found (or you set `FLOCK_GPU=off`), `await` gets an error such as `no GPU available: disabled by FLOCK_GPU=off`. As with other pods, `await pod[gpu] f(x) else fallback` recovers, for example by running `f(x)` inline instead:

```
let result = await pod[gpu] softmax(x) else softmax(x)
```

Software GPUs (Mesa's llvmpipe/lavapipe on Linux, WARP on Windows) count as GPUs: slower than real hardware, but they run the same kernels. `flock gpus` labels them "software".

### Chaining GPU pods

A `pod[gpu]`'s result stays on the GPU until the CPU needs it. Pass its future (not yet awaited) to another `pod[gpu]` call and the second one runs on that data directly, queued behind the first, **without the CPU waiting or any copy back**:

```
var w = pod[gpu] step(f32(0), xs, ys)
for i in 0..1000 {
  w = pod[gpu] step(w, xs, ys)                   // queued, no wait
  if i % 100 == 0 {
    if await pod[gpu] loss(w, xs, ys) < 0.01 { break }   // the only time the CPU waits
  }
}
```

Only `await` copies a result back to the CPU. Queuing has limits so a loop can't run away: at most 16 `pod[gpu]` submissions wait on the GPU at once (the next one waits for the oldest to finish), and with 256 pods that haven't finished, the main program waits for one before it starts another (with exceptions for pods that use [mailboxes](#mailboxes-pods-that-talk) or [shared values](#shared-values)). Arrays sent to the GPU are also remembered: passing the same array (here `xs` and `ys`) to several `pod[gpu]` calls uploads it once, and an awaited GPU result passed back in isn't uploaded again. (Changing an array makes a new one, so the GPU never sees a stale copy.) `flock run --trace` shows, for each GPU pod, how many arrays were uploaded, found already on the GPU, or chained from earlier pods. See `examples/phase6/train.flk`.

The GPU can be lost while a program runs: its driver restarts, for example after a kernel that took too long, or the card is unplugged. Results that were still on it are errors at `await` (`else` works), and the next `pod[gpu]` call opens the GPU again, or another one if it's gone.

### Fused kernels

Steps that feed one another are merged into one GPU kernel, so intermediate arrays are never written to GPU memory:

- `map` of a `map`, or a `zip_with` fed by `map`s → one kernel;
- `reduce` of a `map` / `zip_with` → one kernel (plus the reduction's later passes).

An array used by two later steps is computed once and kept. A fused kernel reads at most 6 arrays (with its output and the scalars, that's the 8 storage buffers every GPU supports); past that, steps stay separate. `flock gpu-plan` shows what was fused:

```
pod[gpu] norm: 1 array parameter(s), 0 scalar parameter(s), 1 kernel(s)
  kernel 1: map (a0) and reduce sum -> r0 (lines 20, 21, fused into one kernel), ...
```

### Under the hood

- Each `map`/`zip_with` becomes a compute kernel with one GPU thread per element (256 per workgroup). Each `reduce` becomes a tree reduction in workgroup shared memory, repeated until one value is left.
- Scalars (parameters, reduction results, array lengths) live in one small buffer that every kernel can read, so reductions never travel back to the CPU between kernels. An `f32` result is computed on the GPU too (by one GPU thread), so it can be chained like an array.
- A `pod[gpu]` future is complete as soon as its work is submitted; `await` then waits for the GPU and copies the result back (once, however many times it's awaited).
- A function's shaders are generated the first time it runs and their GPU pipelines are cached, so calling it again only uploads data and runs the kernels.
- GPU buffers are used again by later calls instead of being made for each one. At most 128 MB of them are kept while nothing uses them, in each process: a waiting `pod[isolated]` process that used the GPU has its own.

---

## Comparing placements: `flock bench`

`flock bench file.flk` runs the whole program several times, each time in a fresh process, with **every** `pod[...]` call made one way:

| Column | Every pod call runs... |
|---|---|
| as written | as the program says |
| inline | as a plain call, right away, on the caller's thread. (A program with a [mailbox](#mailboxes-pods-that-talk) fails here: its pods have to run at the same time.) |
| thread | as `pod[thread]` |
| isolated | as `pod[isolated]` |
| gpu | as `pod[gpu]` |

It prints the whole program's time per column, the time spent in each function that runs in pods (with the number of calls), and whether each run printed the same as the first run that finished:

```
                  as written        inline        thread      isolated           gpu
------------------------------------------------------------------------------------
whole program        1391 ms       1377 ms       1471 ms       1094 ms        834 ms
softmax         2798 ms (4x)   757 ms (4x)  2834 ms (4x)  1744 ms (4x)   760 ms (4x)
output                     -          same          same          same          same
```

- A function that can't run a column's way (e.g. one with an `int` parameter on the GPU) runs as written; its time is marked `*` and a note says why.
- A run that fails or exits says so: in `examples/phase6/pipeline.flk`, the detector calls `exit` on some frames, which only stops an isolated pod; inline or on a thread, it ends the whole run.
- A program that prints its own timings always "differs"; print results, not times, for a useful comparison (see `examples/phase6/softmax.flk`).
- The gpu column is skipped when there's no GPU.
- In the isolated column, pods started *inside* an isolated pod run as written (they're in the worker process), and their time counts as part of that pod's.

---

## Scoping rules

These rules make every function **pure from the outside**, which is what makes `pod[...]` calls safe. All of them are checked before the program runs.

1. Blocks `{ }` create scopes. A variable declared inside isn't visible outside.
2. Parameters and `let` bindings are immutable. `var` bindings are mutable.
3. A `fn` can see: its parameters and locals, all top-level `fn`s and structs, top-level **`let`** constants, and built-ins.
4. A `fn` **can't see top-level `var`s.** Pass them as arguments:
   ```
   var counter = 0
   fn bump() -> int { return counter + 1 }     // error: `counter` is a top-level `var`
   fn bump(c: int) -> int { return c + 1 }     // ok
   counter = bump(counter)
   ```
5. Lambdas capture snapshots (see above).
6. Built-in names (`show`, `map`, ...) can be shadowed by your own variables or functions.

---

## Arrays, strings and ranges

### Indexing

```
let xs = [10, 20, 30]
xs[0]            // 10
"hello"[1]       // "e"  (characters, Unicode-aware)
(5..10)[2]       // 7
```

- Indexes start at `0` and must be `int`s. Negative indexes are not supported.
- Out-of-range indexes are a runtime error (`index 3 is out of bounds (length is 3)`).
- Indexing is instant for arrays, ranges and ASCII strings. A string with non-ASCII characters is walked from the start, so looping over a long non-ASCII string by index is slow; `for ch in s` is fast for any string.

### String interpolation

`{...}` inside a string puts a value there, printed the way `show` prints it:

```
let name = "Ada"
let score = 42
show("{name} scored {score}")          // Ada scored 42
show("next: {score + 1}, {[1, 2]}")    // next: 43, [1, 2]
show("a set: {{1, 2}}")                // a set: {1, 2}
```

- Anything can go between the braces: a name, arithmetic, a call, even another string. It's checked like any other expression, and errors point inside the string.
- `{{` and `}}` are a literal `{` and `}`. A lone `}`, or a `{` without its `}`, is a syntax error that says so.
- **Formats:** a `:` at the end of the braces picks how a value is written: a number format, a width and alignment, or both (`{price:>10.2}`). A `:` inside brackets (a map literal, a lambda's parameter types) belongs to the code.

  | Format | Means | Example |
  |---|---|---|
  | `.2` | that many decimals, never an exponent | `"{3.14159:.2}"` → `3.14`, `"{42:.2}"` → `42.00` |
  | `e` | always an exponent | `"{1500.0:e}"` → `1.5e3` |
  | `.2e` | an exponent and that many decimals | `"{1234:.1e}"` → `1.2e3` |
  | `full` | every digit, never an exponent | `"{1e20:full}"` → `100000000000000000000.0` |

  Up to 300 decimals. A number format works on ints, floats and f32s; anything else is an error. `std.string` has the same as functions: `fixed(x, 2)`, `sci(x)`, `full(x)`.

  **Width and alignment:** before the number format, a format can give a width, so the value takes at least that many characters. This works on any value, strings included, which makes tables and reports line up:

  | Format | Means | Example |
  |---|---|---|
  | `>8` | right-aligned in 8 characters | `"[{"ab":>5}]"` → `[   ab]` |
  | `<8` | left-aligned | `"[{"ab":<5}]"` → `[ab   ]` |
  | `^8` | centered (an odd extra space goes on the right) | `"[{"ab":^5}]"` → `[ ab  ]` |
  | `8` | numbers right-aligned, everything else left | `"[{42:5}]"` → `[   42]` |
  | `0>5` | a fill character, then the alignment | `"{7:0>3}"` → `007`, `"{"ab":*^6}"` → `**ab**` |
  | `>10.2` | width and a number format together | `"[{3.14159:>8.2}]"` → `[    3.14]` |

  - The width counts characters (Unicode scalar values), as `len` does, not bytes: `"[{"né":>4}]"` is `[  né]`. A character that takes two columns on screen (most CJK characters, many emoji) still counts as one.
  - A value wider than the width is written in full, never cut.
  - The fill is any one character except `{`, `}` and `"`; without one it is a space. An alignment needs a width after it, and a width can't start with `0` (write `0>5` to pad with zeros). Widths go up to 10,000.
  - Width and alignment work on any value; a number format (`.2`, `e`, `.2e`, `full`) still needs a number, so `"{name:>8.2}"` is a check error when `name` is a string.
  - A format that doesn't fit these rules is a syntax error pointing at it, which lists what a format can be.
  - For a width known only at run time, use `std.string`'s `pad_left(s, width, fill)` and `pad_right(s, width, fill)`.

  **Rounding:** a number exactly halfway rounds to the even digit, as in Python: `"{2.5:.0}"` is `2`, `"{3.5:.0}"` is `4`, `"{0.125:.2}"` is `0.12`. Most decimals aren't stored exactly, so they round by the value actually stored: `0.15` is a little less than 0.15, so `"{0.15:.1}"` is `0.1`.
- A future must be awaited first: `"{await f}"`. This holds for a future anywhere in the value (`"{[f]}"`), and for a lambda's parameter that turns out to be a future. `show(f)` and `str(f)` still print a future, for debugging.
- Inside `{...}` the code is ordinary code, so a string in it has plain quotes: `"{"x"}"`, not `"{\"x\"}"`. A string with `{...}` can't be a `match` pattern; compare in a guard instead.

### Changing arrays

Only arrays held in a `var` can be changed, element by element:

```
var grid = [[0, 0], [0, 0]]
grid[1][0] = 5           // nested assignment works; so does `people[0].age = 37`
```

Strings and ranges can't be modified in place. Functions like `push` and `map` return **new** arrays and never change the original. To change an array (or a string) held in a `var`, assign the result, or call a method on its own line: `xs.push(4)` is `xs = push(xs, 4)` (see [Changing a value with a method](#changing-a-value-with-a-method)).

### How arrays are stored

You don't have to know this to use arrays, but it helps when they get large:

- `[int]` and `[float]` take 8 bytes per element, and `[f32]` takes 4. Every other array (`[bool]`, `[str]`, structs, nested arrays) takes 32 bytes per element, plus what the elements hold.
- On arrays of numbers, `sort`, `reverse`, `concat` (and `+`), `flatten`, `slice`, `unique`, `sum` and `==` work on the numbers directly, so they're much faster than a loop that does the same.
- Code that runs once per element (a lambda in `map` or `fold`, a `for` loop) doesn't gain much from this: there, running the code is what takes the time.
- `xs = push(xs, v)`, `xs = xs + ys` and `xs = list.concat(xs, ys)` grow the array in place when nothing else holds it, so building an array in a loop is linear. See `push` under [Built-in functions](#built-in-functions) for which places count.

### Ranges

- `start..end` with `int`s; `end` is excluded. `5..2` is empty.
- Ranges work with `for`, `len`, indexing, and every array built-in (`map(0..5, f)`).
- `for`, `len` and indexing take a range of any length that fits in an `int`. The other built-ins go through at most 100,000,000 numbers; a longer range is a runtime error, so a mistake like `map(0..1_000_000_000_000, f)` stops at once instead of running for hours or filling the memory.

---

## Built-in functions

`A`, `B` stand for any type; "iterable" means an array, range or string (a string's elements are its characters as `str`, a range's are `int`s).

| Function | Type | Description |
|---|---|---|
| `show(a, b, ...)` | any values → `()` | Prints the values separated by spaces, then a newline. Strings print without quotes (but are quoted inside arrays). |
| `len(xs)` | iterable → `int` | Number of elements, characters, or numbers in a range. Instant, except on strings with non-ASCII characters, which are counted. |
| `map(xs, f)` | iterable of `A`, `fn(A) -> B` → `[B]` | New array of `f(x)` for each element. |
| `filter(xs, f)` | iterable of `A`, `fn(A) -> bool` → `[A]` | New array of the elements where `f(x)` is `true`. |
| `reduce(xs, f)` | iterable of `A`, `fn(A, A) -> A` → `A` | Combines elements left to right, starting from the first: `reduce([1,2,3], f)` is `f(f(1, 2), 3)`. Runtime error on an empty array. On `[f32]`, `(a, b) => a + b` and `(a, b) => a * b` instead combine in a tree, the same as `pod[gpu]` (see [Results and rounding](#results-and-rounding)), so `reduce([f32(-0.0)], (a, b) => a + b)` is `0.0`. |
| `fold(xs, start, f)` | iterable of `A`, `B`, `fn(B, A) -> B` → `B` | Like `reduce` but starts from `start`. Works on empty arrays. The result can be a different type from the elements. |
| `push(xs, v)` | `[A]`, `A` → `[A]` | New array with `v` added at the end. The original is unchanged. `xs = push(xs, v)` is fast when both sides name the same place: a variable, or a field, index or map value of one (`p.items = push(p.items, v)`, `grid[i] = push(grid[i], v)`, `m[e.key].xs = push(m[e.key].xs, v)`; the index can be any expression without calls: variables, literals, fields, indexes and arithmetic), and so is `p.items.push(v)` or `m[e.key].xs.push(v)` on its own line, with the same rule for indexes. When nothing else holds the array, it grows in place instead of being copied, so building an array in a loop is linear. Taking a record out, changing it and putting it back is fast too: `var s = m[k]` (or `map.get_or(m, k, d)`), then `s.xs = push(s.xs, v)`, then `m[k] = s`, as long as the lines in between don't use `m`. |
| `zip_with(xs, ys, f)` | iterables of `A` and `B`, `fn(A, B) -> C` → `[C]` | New array of `f(x, y)` for each pair of elements. The two must have the same length (runtime error otherwise). |
| `str(x)` | any → `str` | Text form of any value (same as `show` prints it). |
| `int(x)` | int, float, bool or str → `int` | Float: drops the fraction (`int(-3.9)` is `-3`). Bool: `1`/`0`. String: parses it (runtime error if it isn't a number). |
| `float(x)` | int, float or str → `float` | |
| `abs(x)` | number → same type | |
| `sqrt(x)`, `exp(x)` | number → `float` | `sqrt` of a negative number is `NaN`; `exp` of a large number is `inf`. |
| `pow(a, b)` | numbers → `int` if both ints, else `float` | An int power must not be negative: `pow(2, -1)` is a check error, a negative int exponent computed at run time is a runtime error; `pow(2.0, -1)` works. |
| `min(a, b)`, `max(a, b)` | numbers → `int` if both ints, else `float` | For a whole array: `reduce(xs, min)`. |
| `thread_id()` | → `int` | `0` in the main program; the pod's number inside a pod. |
| `clock()` | → `float` | Seconds since the program started. |
| `f32(x)` | number or str → `f32` | Converts to a 32-bit float. |
| `pod_id()` | → `int` | The operating-system process id (differs inside `pod[isolated]`). |
| `exit(code)` | `int` → `()` | Ends the current process immediately with that exit code (0 to 255; anything else is a runtime error, because some systems would wrap it around to 0 = success): the whole program, or just the pod inside `pod[isolated]`. |
| `assert(cond)` | `bool` → `()` | Stops the program with "assertion failed" when `cond` is false. |
| `assert_eq(a, b)` | `A`, `A` → `()` | Stops the program when `a != b`, showing both values. |
| `type_of(x)` | any → `str` | The exact type, e.g. `"[int]"`, `"fn(str) -> bool"`, `"Point"` (see [Types](#types)). |

`show`, `map`, `filter`, `reduce`, `fold`, `push` and `type_of` can only be called directly (wrap them in a lambda to pass them around, e.g. `(x) => type_of(x)`). The others can also be passed as values, e.g. `reduce(xs, max)`.

### `reduce` vs `fold`

```
reduce([3, 8, 1], max)                          // 8
fold([1, 2, 3], 0, (acc, x) => acc + x)         // 6
fold([], 0, (acc, x) => acc + x)                // 0
fold(["a", "b"], "", (acc, s) => acc + s)       // "ab"
fold(nums, 0, (n, x) => if x > 2 { n + 1 } else { n })   // count of items > 2
```

---

## Errors

Every error shows the file, line, column and the offending code:

```
error[check]: expected int, found str
 --> examples/phase2/type_err.flk:7:20
  |
7 | let size = area(3, "4")
  |                    ^^^
```

| Kind | When | Effect |
|---|---|---|
| `error[syntax]` | The code can't be parsed. | Nothing runs. |
| `error[check]` | Type errors, scoping mistakes, unused values, missing returns. | Nothing runs. |
| `error[runtime]` | Division by zero, overflow, bad index, bad conversion, runaway recursion. | The program stops; output printed before the error stays. |

`flock run` and `flock check` exit with code `1` on an error, `0` on success. Only the first error is reported.

An error inside a pod is reported at its `await`, with a note naming the pod (see [Errors in pods](#errors-in-pods)). To recover from a failed pod, use `await f else fallback`. There is no `try`/`catch` for errors outside pods.

---

## The REPL

`flock repl` runs code entry by entry.

- Variables, functions and structs persist between entries.
- Each entry is checked before it runs. An entry that fails (at check time or while running) defines nothing: its names are forgotten.
- The value of an expression is printed (strings with quotes). `()` results print nothing.
- If a line has unclosed `(`, `[` or `{`, the REPL waits for more lines (the prompt changes to `.`).
- Errors number the lines from the start of the session, empty lines at the prompt not counted. An error in a function from an earlier entry shows that entry's line.
- `main` is **not** called automatically in the REPL.
- `exit`, `quit`, or Ctrl+Z (Windows) / Ctrl+D (macOS/Linux) leaves.

---

## Keywords

`let` `var` `fn` `struct` `enum` `match` `return` `if` `else` `while` `for` `in` `break` `continue` `true` `false` `and` `or` `not` `pod` `await` `import` `pub` `as`

---

## Not yet supported

| Feature | Planned |
|---|---|
| Games: window, input, 2D drawing, sound | Phase 9 |
| Loops on the GPU (`while` / `for` inside `pod[gpu]`) | Phase 11 |
| Native compilation (`flock build`) | Phase 12 |
| `i32`/`u32` and indexing on the GPU, `matmul`/`scan`/`sort` kernels, mailboxes for isolated pods, block comments, negative indexes | Not scheduled yet |
