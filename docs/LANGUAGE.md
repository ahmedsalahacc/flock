# Flock Language Reference

This describes **everything Flock supports today (Phase 1)**. Features planned for later phases are listed at the end.

- [Running Flock](#running-flock)
- [Program structure](#program-structure)
- [Comments and lines](#comments-and-lines)
- [Values and types](#values-and-types)
- [Variables: `let` and `var`](#variables-let-and-var)
- [Operators](#operators)
- [Blocks and `if`](#blocks-and-if)
- [Loops](#loops)
- [Functions](#functions)
- [Lambdas](#lambdas)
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
flock run <file.flk>    Run a program
flock repl              Interactive session
flock --version         Print the version
flock help              Show help
```

Source files use the `.flk` extension and UTF-8 text. (Without `cargo install --path .`, use `cargo run -- run file.flk`.)

---

## Program structure

A program is a list of statements run **top to bottom**. Functions (`fn`) can be declared anywhere at the top level and called before their definition (they are *hoisted*).

If the program defines `fn main()`, it is called **automatically after** all top-level statements have run. `main` must take no parameters.

```
show("top-level code runs first")

fn main() {
  show("then main")
}
```

Both styles work: a script with only top-level statements, or a program built around `main`.

---

## Comments and lines

```
// A line comment runs to the end of the line.

show(1); show(2)      // `;` separates statements on one line

let total = 1 +       // an operator at the end of a line
            2 +       // continues the expression
            3

let xs = [            // newlines are allowed inside ( ), [ ] after commas
  1,
  2,
]                     // trailing commas are fine
```

- A statement ends at a **newline** or `;`.
- There are no block comments yet.
- Windows (`\r\n`) line endings are fine.

---

## Values and types

| Type | Examples | Notes |
|---|---|---|
| `int` | `42`, `-7`, `1_000_000` | 64-bit signed. `_` separators allowed. Overflow is an **error**, never a silent wrap. |
| `float` | `3.14`, `0.5`, `2.0` | 64-bit. Needs digits on both sides of `.` (`.5` and `5.` are not valid). No `1e9` notation yet. Shown with a decimal: `3.0`. |
| `bool` | `true`, `false` | Lowercase only. |
| `str` | `"hello"`, `"line\n"` | UTF-8 text. Escapes: `\n` `\t` `\"` `\\`. Strings can't span lines. Immutable. |
| array | `[1, 2, 3]`, `[]`, `[1, "a", true]` | Ordered list; elements can be of any (mixed) type for now. |
| range | `0..10` | Integers from start up to **but not including** end. Lazy: `0..1_000_000_000` costs nothing. |
| function | `add`, `(x) => x + 1`, `show` | Functions are values: store them, pass them, return them. |
| unit | `()` | "No value". Returned by `show`, loops, an `if` with no `else` that didn't run, etc. Can't be written directly. |

`type_of(x)` returns the type name as a string: `"int"`, `"float"`, `"bool"`, `"str"`, `"array"`, `"range"`, `"function"`, `"unit"`.

**Values behave as copies.** Assigning or passing an array never lets two places change the same data:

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
let name = "Flock"         // immutable
var count = 0              // mutable
count = count + 1          // only `var` can be reassigned

let ratio: float = 0.5     // optional type annotation (checked from Phase 2)
```

- `let` bindings can't be reassigned: `name = "x"` is an error.
- **Shadowing** is allowed: declaring the same name again creates a new binding.
  ```
  let x = 5
  let x = "five"     // new binding; the old one is hidden
  ```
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
| 9 | `f(x)` `xs[i]` | Call, index |

Use parentheses to override: `(1 + 2) * 3`.

### Arithmetic

| Expression | Result | Rule |
|---|---|---|
| `7 + 2`, `7 - 2`, `7 * 2` | `9`, `5`, `14` | int with int stays int |
| `10 / 4`, `9 / 3` | `2.5`, `3.0` | **`/` always gives a float** |
| `7 % 3`, `-7 % 3` | `1`, `-1` | remainder takes the sign of the left side |
| `7.5 % 2` | `1.5` | `%` also works on floats |
| `2 * 1.5` | `3.0` | mixing int and float gives a float |
| `1 / 0`, `1.0 / 0.0`, `5 % 0` | error | division by zero is always an error |
| `9223372036854775807 + 1` | error | integer overflow is an error |

To get whole-number division, use `int(a / b)`.

### Joining

```
"ab" + "cd"        // "abcd"
[1, 2] + [3]       // [1, 2, 3]
"n = " + str(5)    // "n = 5"; "n = " + 5 is an error, convert with str()
```

### Comparison

- `==` and `!=` work on **any** two values and compare deeply: `[1, [2]] == [1, [2]]` is `true`. `1 == 1.0` is `true`. Values of different types are simply not equal (`1 == "1"` is `false`).
- `<` `<=` `>` `>=` work on numbers (int and float can be mixed) and on strings (alphabetical by Unicode code point).
- Chaining is not allowed: write `0 < x and x < 10`, not `0 < x < 10`.

### Logic

- `and`, `or`, `not` (there is no `&&`, `||` or `!`).
- Operands must be `bool`. **There is no "truthiness"**: `if 1 { }` and `not 0` are errors.
- `and` / `or` short-circuit: the right side isn't evaluated if the left side decides the result.

---

## Blocks and `if`

A block `{ ... }` is a list of statements. **Its value is the value of its last statement**, if that statement is an expression; otherwise the block's value is `()`.
(This applies to `if` branches, bare blocks and lambda bodies. A `fn` body is the exception: functions return values only with `return`.)

`if` is an **expression**, so it produces a value:

```
let size = if n > 100 { "big" } else { "small" }

let grade = if score >= 90 { "A" }
else if score >= 80 { "B" }        // `else` may start on the next line
else { "C" }

if ready { show("go") }            // used as a statement
```

- The condition must be a `bool`.
- Braces are required; there are no parentheses around the condition.
- An `if` without `else` produces `()` when the condition is false.

A bare block can also be used as an expression to group work:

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
```

- `for` works over ranges, arrays and strings.
- The loop variable is a fresh immutable binding on each iteration.
- `for` loops over a **snapshot**: changing the array inside the loop doesn't change what the loop visits.
- `break` exits the innermost loop; `continue` skips to its next iteration.
- Loops produce `()`.

There is no C-style `for (i = 0; ...)`; use a range.

---

## Functions

```
fn add(a: int, b: int) -> int {
  return a + b
}

fn sign(x) {
  if x < 0 { return -1 }        // `return` can leave early
  if x == 0 { return 0 }
  return 1
}

fn greet(name) {
  show("hi " + name)            // no `return`: the function returns () (no value)
}
```

**Functions return values only with `return`.** A function whose body ends without `return` returns `()`.
If a function's last line produces a value but doesn't return it, that's an error, because it's almost
always a forgotten `return`:

```
fn area(w, h) {
  w * h        // error: `area` ends with a value but doesn't return it
}
```

`return` works with any expression, including `if`:

```
fn fib(n) {
  return if n < 2 { n } else { fib(n - 1) + fib(n - 2) }
}
```

Lambdas, `if` expressions and blocks are different: they produce their last expression's value
implicitly (see [Blocks and `if`](#blocks-and-if) and [Lambdas](#lambdas)).

- Declared with `fn`, **at the top level only** (use a lambda inside a function).
- Parameters are immutable inside the function. To modify one, copy it: `var n = n`.
- Type annotations (`a: int`, `-> int`) are optional and **not checked yet**; they will be from Phase 2.
- `return` with no value returns `()`.
- `return` is only allowed inside a function or lambda.
- Calling with the wrong number of arguments is an error.
- Recursion works. More than 10,000 nested calls is reported as a stack overflow error.
- Functions are values: `let f = add; f(1, 2)`, or `reduce(xs, max)`.

---

## Lambdas

Anonymous functions, written with `=>`. Unlike `fn`, **a lambda returns its last expression automatically**,
so short lambdas stay short (`return` also works inside a lambda's block body):

```
let double = (x) => x * 2
let add = (a, b) => a + b
let hello = () => "hello"
let describe = (x) => {          // a block body for several statements
  let kind = type_of(x)
  "a " + kind
}
```

- Parentheses around the parameters are always required, even for one parameter.
- Lambdas can be created anywhere, passed to functions, and returned from functions:

```
fn make_adder(n) {
  return (x) => x + n
}
let add5 = make_adder(5)
show(add5(10))       // 15
```

### Captures are snapshots

A lambda captures a **copy of the values** visible where it is created. Changing the variable later doesn't affect the lambda, and the lambda can't assign to captured variables:

```
var k = 1
let f = (x) => x + k
k = 100
show(f(0))           // 1, not 100

var total = 0
let add = (x) => { total = total + x }   // error when called: lambdas capture values, not variables
```

To accumulate, return the new value instead (or use `fold`).

---

## Scoping rules

These rules make every function **pure from the outside**, which is what will make `pod[...]` calls safe later.

1. Blocks `{ }` create scopes. A variable declared inside isn't visible outside.
2. Parameters and `let` bindings are immutable. `var` bindings are mutable.
3. A `fn` can see: its parameters and locals, all top-level `fn`s, top-level **`let`** constants, and built-ins.
4. A `fn` **can't see top-level `var`s.** Pass them as arguments:
   ```
   var counter = 0
   fn bump() { return counter + 1 }     // error: `counter` is a top-level `var`
   fn bump(c) { return c + 1 }          // ok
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
- Out-of-range indexes are an error (`index 3 is out of bounds (length is 3)`).

### Changing arrays

Only arrays held in a `var` can be changed, element by element:

```
var grid = [[0, 0], [0, 0]]
grid[1][0] = 5           // nested assignment works
```

Strings and ranges can't be modified in place. Functions like `push` and `map` return **new** arrays and never change the original.

### Ranges

- `start..end` with `int`s; `end` is excluded. `5..2` is empty.
- Ranges work with `for`, `len`, indexing, `==`, and every array built-in (`map(0..5, f)`).

---

## Built-in functions

| Function | Returns | Description |
|---|---|---|
| `show(a, b, ...)` | `()` | Prints the values separated by spaces, then a newline. `show()` prints an empty line. Strings print without quotes (but are quoted inside arrays). |
| `len(x)` | int | Number of elements in an array, characters in a string, or numbers in a range. |
| `map(xs, f)` | array | New array of `f(x)` for each element. |
| `filter(xs, f)` | array | New array of the elements where `f(x)` is `true`. `f` must return a `bool`. |
| `reduce(xs, f)` | value | Combines elements left to right, starting from the first: `reduce([1,2,3], f)` is `f(f(1, 2), 3)`. Error on an empty array. |
| `fold(xs, start, f)` | value | Like `reduce` but starts from `start`: `fold([1,2,3], 0, f)` is `f(f(f(0, 1), 2), 3)`. Works on empty arrays (returns `start`). The result can be a different type from the elements. |
| `push(xs, v)` | array | New array with `v` added at the end. The original is unchanged. |
| `str(x)` | str | Text form of any value (same as `show` prints it). |
| `int(x)` | int | From float: drops the fraction (`int(-3.9)` is `-3`). From bool: `1`/`0`. From string: parses it (`int(" 12 ")` is `12`), error if it isn't a number. |
| `float(x)` | float | From int or float; from a string, parses it. |
| `abs(x)` | int or float | Absolute value; keeps ints as ints. |
| `sqrt(x)` | float | Square root. Error for negative numbers. |
| `exp(x)` | float | e to the power x. |
| `pow(a, b)` | int or float | `a` to the power `b`. Int to a non-negative int power gives an int (overflow is an error); anything else gives a float. |
| `min(a, b)`, `max(a, b)` | number | The smaller / larger of two numbers. For a whole array: `reduce(xs, min)`. |
| `type_of(x)` | str | The type name (see [Values and types](#values-and-types)). |

`map`, `filter`, `reduce`, `fold` and `push` accept arrays, ranges and strings (a string is treated as its characters).

### `reduce` vs `fold`

```
reduce([3, 8, 1], max)                          // 8
reduce([], max)                                 // error: empty array

fold([1, 2, 3], 0, (acc, x) => acc + x)         // 6
fold([], 0, (acc, x) => acc + x)                // 0
fold(["a", "b"], "", (acc, s) => acc + s)       // "ab"
fold(nums, 0, (n, x) => if x > 2 { n + 1 } else { n })   // count of items > 2
```

---

## Errors

Every error stops the program and shows the file, line, column and the offending code:

```
error[runtime]: division by zero
 --> examples/phase0/bad.flk:3:9
  |
3 | show(10 / (5 - 5))
  |         ^
```

- `error[syntax]`: the code couldn't be parsed. Nothing runs.
- `error[runtime]`: something went wrong while running. Output printed before the error stays.

`flock run` exits with code `1` on an error, `0` on success.

There is no `try`/`catch` yet; error handling for failed pods arrives in Phase 4.

---

## The REPL

`flock repl` runs code line by line.

- Variables and functions persist between entries.
- The value of an expression is printed (strings with quotes). `()` results print nothing.
- If a line has unclosed `(`, `[` or `{`, the REPL waits for more lines (the prompt changes to `.`).
- `main` is **not** called automatically in the REPL.
- `exit`, `quit`, or Ctrl+Z (Windows) / Ctrl+D (macOS/Linux) leaves.

---

## Keywords

`let` `var` `fn` `return` `if` `else` `while` `for` `in` `break` `continue` `true` `false` `and` `or` `not`

`pod` and `await` will become keywords in Phase 3.

---

## Not yet supported

| Feature | Planned |
|---|---|
| Type checking of annotations, `flock check` | Phase 2 |
| Structs (`struct Point { x: float, y: float }`) | Phase 2 |
| `pod[thread]`, futures, `await` | Phase 3 |
| `pod[isolated]`, `await f else fallback` | Phase 4 |
| `pod[gpu]`, `f32` arrays | Phase 5 |
| Modules / imports, block comments, string interpolation, `1e9` notation, negative indexes, maps/dictionaries | Not scheduled yet |
