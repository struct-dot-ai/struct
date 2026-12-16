# struct-alerts

Struct's alert templates format Slack cards, numbers, units and short lines of text.
The renderer escapes text for Slack and fits it to the available space.

Every function takes everything it needs as arguments and returns a value. Nothing reads a clock, a
file, the network or a random number, nothing is async, and no input makes a function panic: where
the code it reproduces raises an error, the function returns `None`. The crate forbids `unsafe`, and
outside tests it denies `unwrap`, `expect`, indexing and the other panicking shortcuts.

## Areas

See [the module list](src/lib.rs) for individual card families. Three modules provide shared formatting rules.

| Module | What it holds |
|---|---|
| [`py`](src/py.rs) | Python's own behaviour that an area's text depends on: number text and rounding, the string methods and character classes whose Unicode rules differ from Rust's, `json.dumps`, SHA-256 and a `datetime`'s text |
| [`zone`](src/zone.rs) | Time zones as Python's `zoneinfo` reads them, from IANA rules compiled into the crate |
| [`mrkdwn`](src/mrkdwn.rs) | Escapes Slack text and truncates it without splitting an entity |

## What `py` offers

Each function does what the Python expression beside it does, as CPython 3.12 does it, and answers
`None` where Python raises. Use these, never Rust's own float formatting or case mapping, wherever
the text must match Python's.

A size is held to what Python takes and what a card can use. `general`, `fixed` and
`fixed_grouped` answer `None` past a precision or number of places of 2,147,482,623, where Python
raises `ValueError`. `fixed`, `fixed_grouped`, `ljust` and `rjust` also answer `None` past 2^20
places or spaces of padding, which Python writes out, megabytes long, and no card asks for.

| Function | Python |
|---|---|
| `round(x, ndigits)`, `round_whole(x)` | `round(x, ndigits)`, `round(x)`: half to even, from the float's exact value |
| `trunc(x)`, `floor(x)`, `ceil(x)` | `int(x)`, `math.floor(x)`, `math.ceil(x)`, as floats |
| `int_text(x)`, `int_grouped(x)`, `grouped(n)` | `str(int(x))`, `format(int(x), ",")`, `format(n, ",")` |
| `fixed(x, places)`, `fixed_grouped(x, places)` | `format(x, f".{places}f")`, `format(x, f",.{places}f")` |
| `general(x, precision)` | `format(x, f".{precision}g")`; `format(x, "g")` is precision 6 |
| `float_text(x)` | `str(x)` and `repr(x)` of a float |
| `divmod(a, b)`, `divmod_int(a, b)` | `divmod` of floats, and of ints |
| `sum(xs)`, `min(xs)`, `max(xs)` | `sum`, `min`, `max` of floats, NaN where Python puts it |
| `parse_float(text)`, `parse_int(text)` | `float(text)`, `int(text)`, Unicode digits and spaces included |
| `parse_int_text(text)` | `str(int(text))`: the integer at any size, as its digits |
| `len(s)`, `slice(s, start, stop)`, `find(s, sub)` | `len(s)`, `s[start:stop]`, `s.find(sub)`, in code points |
| `lower(s)`, `upper(s)`, `capitalize(s)` | `s.lower()`, `s.upper()`, `s.capitalize()`, with Python 3.12's Unicode 15.0 |
| `is_space(c)`, `strip(s)`, `lstrip(s)`, `rstrip(s)`, `split(s)` | `c.isspace()`, and `strip`, `lstrip`, `rstrip` and `split` with no argument |
| `is_decimal(c)`, `is_word(c)` | `c.isdecimal()` and `c.isalnum() or c == "_"`: what `\d` and `\w` match in a `re` pattern |
| `ljust(s, width)`, `rjust(s, width)` | `s.ljust(width)`, `s.rjust(width)`, `format(s, "<w")`, `format(s, ">w")` |
| `repr(s)`, `str_of(value)` | `repr(s)` of a string, `str(value)` of what `json.loads` makes |
| `json_dumps(value, sort_keys, separators)` | `json.dumps(value, sort_keys=..., separators=...)`, with `ensure_ascii` |
| `sha256_hex(text)` | `hashlib.sha256(text.encode()).hexdigest()` |
| `PyDateTime`, `isoformat(at)` | A `datetime`, naive or with an offset, and its `isoformat()` |
| `fromisoformat(text)`, `PyDateTime::utc` | `datetime.fromisoformat(text)`, and its instant (a naive one read as UTC) |
| `strftime(wall, format)` | `strftime` in the C locale: `%Y %m %d %H %I %M %S %p %b %%` and the `%-` forms |

Not here, because the renderer does not use them: `str.title`, `splitlines`, `center`, `zfill`,
`casefold`, `textwrap` and `locale`. Nor regular expressions: an area writes the few patterns it
ports by hand, with `is_space`, `is_decimal` and `is_word` for `\s`, `\d` and `\w` (and so `\b`),
which match Unicode in Python. Two more of Python's rules matter there: `$` also matches before a
final newline, and with `re.IGNORECASE` a pattern's `i` also matches `İ` (U+0130) and `ı` (U+0131),
its `s` matches `ſ` (U+017F) and its `k` the Kelvin sign (U+212A).

## Time zones

`Zone::named(name)` is `ZoneInfo(name)`, refusing a name that is not a zone, as Python does.
`zone.local(at)` is `at.astimezone(zone)`: the clock's date and time, `fold`, the offset and the
abbreviation as `tzname()` gives it (`PST`, or digits such as `+0545` where the zone has no
letters). `zone.instant(wall, fold)` reads a clock reading back as an instant, as Python does in
the hour the clock skips and the hour it repeats.

The rules come from chrono-tz's copy of the IANA database (release 2025b), compiled in.
Python's `tzdata` release 2024a uses older rules, so a zone that changed between the two
answers differently for the times the change touches. Compared over every zone, at each change from
1900 to 2099 and inside every skipped and repeated hour from 1970: these differences apply from 1970 onward.

- `America/Asuncion` from 2025-03-23: Paraguay stays on -03 all year in 2025b; 2024a goes back to -04
  each winter.
- `MET`: abbreviated `CET` and `CEST` in 2025b, `MET` and `MEST` in 2024a.
- Before 2000, the history of Mexico (`America/Cancun`, `America/Merida`), Portugal
  (`Europe/Lisbon`, `Atlantic/Azores`, `Atlantic/Madeira`, `WET`, `Portugal`), `EET` and Iran in 1978.
- `America/Nuuk`: Python says `fold=1` for an hour after 2023-10-29T01:00Z, where its clock repeats
  nothing; `zone` says 0. The offset and abbreviation agree.
- `Factory` is a zone in 2024a and not here; `America/Coyhaique` is new in 2025b.
- From 2100, every zone with daylight saving time: chrono-tz keeps the offset of its last change in
  2099, where Python goes on applying the rule.

## Checks

Run these commands from the repository root.

```bash
cargo test -p struct-alerts
cargo clippy -p struct-alerts --all-targets -- -D warnings
cargo fmt --check
```
