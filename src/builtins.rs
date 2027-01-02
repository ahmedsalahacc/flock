//! Every function implemented in Rust, by number: the built-ins a program
//! can always call ([`Builtin`]) and the standard library's `extern fn`s
//! ([`Extern`]). The checker looks a name up once; from then on a call
//! goes straight to its code, without comparing names.

/// What a function may do besides computing its result. The checker works
/// out each function's effect from what it calls (design rule 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effect {
    /// Only computes: the same arguments always give the same result.
    Pure,
    /// Reads something that changes between runs (the time, OS randomness).
    Nondet,
    /// Talks to the outside world (the console, files, sleeping).
    Io,
}

impl Effect {
    pub fn word(self) -> &'static str {
        match self {
            Effect::Pure => "pure",
            Effect::Nondet => "nondet",
            Effect::Io => "io",
        }
    }
}

/// An enum of functions, each with its name and its effect.
macro_rules! functions {
    ($(#[$doc:meta])* $kind:ident { $($id:ident $name:literal $effect:ident,)* }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $kind { $($id,)* }

        impl $kind {
            pub const ALL: &'static [$kind] = &[$($kind::$id,)*];

            pub fn name(self) -> &'static str {
                match self { $($kind::$id => $name,)* }
            }

            pub fn from_name(name: &str) -> Option<$kind> {
                match name { $($name => Some($kind::$id),)* _ => None }
            }

            pub fn effect(self) -> Effect {
                match self { $($kind::$id => Effect::$effect,)* }
            }
        }

        impl std::fmt::Display for $kind {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.name())
            }
        }
    };
}

functions! {
    /// A function every program can call by its plain name.
    Builtin {
        Show "show" Io,
        Len "len" Pure,
        Map "map" Pure,
        Filter "filter" Pure,
        Reduce "reduce" Pure,
        Fold "fold" Pure,
        Push "push" Pure,
        Str "str" Pure,
        Int "int" Pure,
        Float "float" Pure,
        Abs "abs" Pure,
        Sqrt "sqrt" Pure,
        Exp "exp" Pure,
        Pow "pow" Pure,
        Min "min" Pure,
        Max "max" Pure,
        TypeOf "type_of" Pure,
        ThreadId "thread_id" Nondet,
        Clock "clock" Nondet,
        PodId "pod_id" Nondet,
        Exit "exit" Io,
        F32 "f32" Pure,
        ZipWith "zip_with" Pure,
        Set "set" Pure,
        Get "get" Pure,
        Insert "insert" Pure,
        Remove "remove" Pure,
        Contains "contains" Pure,
        Keys "keys" Pure,
        Values "values" Pure,
        Union "union" Pure,
        Intersect "intersect" Pure,
        Difference "difference" Pure,
        Assert "assert" Pure,
        AssertEq "assert_eq" Pure,
        // `"{x:.2}"` (the parser makes it; no program can name it).
        Format "#format" Pure,
    }
}

impl Builtin {
    /// Does it only compute a new value? (Its result shouldn't be unused.)
    pub fn only_computes(self) -> bool {
        use Builtin::*;
        !matches!(
            self,
            Show | ThreadId | Clock | PodId | Exit | Assert | AssertEq
        )
    }
}

functions! {
    /// An `extern fn` of the standard library. Its name leaves out the
    /// `std.`; its code is in `interp/stdlib.rs`. The checker rejects an
    /// `extern fn` that isn't here.
    ///
    /// Effects: the clock, the OS's randomness and the program's arguments
    /// give a different answer on different runs, and which pod finishes
    /// first, or in time, depends on timing.
    Extern {
        // std.string
        StringSplit "string.split" Pure,
        StringJoin "string.join" Pure,
        StringTrim "string.trim" Pure,
        StringReplace "string.replace" Pure,
        StringStartsWith "string.starts_with" Pure,
        StringEndsWith "string.ends_with" Pure,
        StringUpper "string.upper" Pure,
        StringLower "string.lower" Pure,
        StringRepeat "string.repeat" Pure,
        StringSlice "string.slice" Pure,
        StringFind "string.find" Pure,
        StringChars "string.chars" Pure,
        StringParseInt "string.parse_int" Pure,
        StringParseFloat "string.parse_float" Pure,
        StringCharCode "string.char_code" Pure,
        StringFromCharCode "string.from_char_code" Pure,
        StringFixed "string.fixed" Pure,
        StringSci "string.sci" Pure,
        StringFull "string.full" Pure,
        StringPadLeft "string.pad_left" Pure,
        StringPadRight "string.pad_right" Pure,
        // std.list
        ListSort "list.sort" Pure,
        ListSortBy "list.sort_by" Pure,
        ListReverse "list.reverse" Pure,
        ListSlice "list.slice" Pure,
        ListConcat "list.concat" Pure,
        ListZip "list.zip" Pure,
        ListEnumerate "list.enumerate" Pure,
        ListAny "list.any" Pure,
        ListAll "list.all" Pure,
        ListFind "list.find" Pure,
        ListIndexOf "list.index_of" Pure,
        ListSum "list.sum" Pure,
        ListProduct "list.product" Pure,
        ListUnique "list.unique" Pure,
        ListFlatten "list.flatten" Pure,
        ListTake "list.take" Pure,
        ListDrop "list.drop" Pure,
        ListChunks "list.chunks" Pure,
        ListSetAt "list.set_at" Pure,
        ListRepeat "list.repeat" Pure,
        // std.map
        MapEntries "map.entries" Pure,
        MapMerge "map.merge" Pure,
        MapFromEntries "map.from_entries" Pure,
        // std.math
        MathFloor "math.floor" Pure,
        MathCeil "math.ceil" Pure,
        MathRound "math.round" Pure,
        MathTrunc "math.trunc" Pure,
        MathLog "math.log" Pure,
        MathLog2 "math.log2" Pure,
        MathLog10 "math.log10" Pure,
        MathSin "math.sin" Pure,
        MathCos "math.cos" Pure,
        MathTan "math.tan" Pure,
        MathAsin "math.asin" Pure,
        MathAcos "math.acos" Pure,
        MathAtan "math.atan" Pure,
        MathAtan2 "math.atan2" Pure,
        MathHypot "math.hypot" Pure,
        MathClamp "math.clamp" Pure,
        MathSign "math.sign" Pure,
        MathIsNan "math.is_nan" Pure,
        MathIsInf "math.is_inf" Pure,
        MathIsFinite "math.is_finite" Pure,
        MathDiv "math.div" Pure,
        MathMod "math.mod" Pure,
        // std.bits
        BitsBand "bits.band" Pure,
        BitsBor "bits.bor" Pure,
        BitsBxor "bits.bxor" Pure,
        BitsBnot "bits.bnot" Pure,
        BitsShl "bits.shl" Pure,
        BitsShr "bits.shr" Pure,
        BitsUshr "bits.ushr" Pure,
        BitsWrappingAdd "bits.wrapping_add" Pure,
        BitsWrappingSub "bits.wrapping_sub" Pure,
        BitsWrappingMul "bits.wrapping_mul" Pure,
        BitsCountOnes "bits.count_ones" Pure,
        BitsLeadingZeros "bits.leading_zeros" Pure,
        BitsTrailingZeros "bits.trailing_zeros" Pure,
        // std.random
        RandomMix "random.mix" Pure,
        RandomRandomSeed "random.random_seed" Nondet,
        // std.io
        IoPrint "io.print" Io,
        IoEprint "io.eprint" Io,
        IoReadLine "io.read_line" Io,
        // std.fs
        FsReadFile "fs.read_file" Io,
        FsWriteFile "fs.write_file" Io,
        FsAppendFile "fs.append_file" Io,
        FsExists "fs.exists" Io,
        FsListDir "fs.list_dir" Io,
        FsRemove "fs.remove" Io,
        // std.env
        EnvArgs "env.args" Nondet,
        EnvEnv "env.env" Nondet,
        // std.time
        TimeNow "time.now" Nondet,
        TimeClock "time.clock" Nondet,
        TimeSleep "time.sleep" Io,
        // std.mailbox (`new`: two calls give two mailboxes)
        MailboxNew "mailbox.new" Nondet,
        MailboxSend "mailbox.send" Io,
        MailboxRecv "mailbox.recv" Nondet,
        MailboxOffer "mailbox.offer" Io,
        MailboxPoll "mailbox.poll" Nondet,
        MailboxClose "mailbox.close" Io,
        // std.shared (`new`: two calls give two values)
        SharedNew "shared.new" Nondet,
        SharedUpdate "shared.update" Io,
        SharedUpdateGet "shared.update_get" Io,
        SharedRead "shared.read" Nondet,
        // std.game
        GameMeasure "game.measure" Pure,
        GameSavePicture "game.save_picture" Io,
        GameOpen "game.open" Io,
        GameNextInput "game.next_input" Io,
        GameShowFrame "game.show_frame" Io,
        GameClose "game.close" Io,
        GameReadImage "game.read_image" Io,
        GameReadSound "game.read_sound" Io,
        GamePlaySound "game.play_sound" Io,
        GamePlaySounds "game.play_sounds" Io,
        // std.pod
        PodsAwaitAny "pods.await_any" Nondet,
        PodsAwaitTimeout "pods.await_timeout" Nondet,
        PodsCores "pods.cores" Nondet,
    }
}

impl Extern {
    /// Can it wait for other pods? An update of a `Shared` can't use it then:
    /// what it can't do, for the error.
    pub fn not_in_an_update(self) -> Option<&'static str> {
        use Extern::*;
        match self {
            MailboxSend | MailboxRecv | MailboxOffer | MailboxPoll | MailboxClose => {
                Some("use a mailbox")
            }
            SharedUpdate | SharedUpdateGet | SharedRead => Some("read or update a `Shared`"),
            PodsAwaitAny | PodsAwaitTimeout => Some("`await` a pod"),
            _ => None,
        }
    }

    /// Does it use a mailbox or a `Shared`? (Not `new`: that's for later.)
    pub fn talks(self) -> bool {
        use Extern::*;
        matches!(
            self,
            MailboxSend
                | MailboxRecv
                | MailboxOffer
                | MailboxPoll
                | MailboxClose
                | SharedUpdate
                | SharedUpdateGet
                | SharedRead
        )
    }

    /// The function behind an `extern fn`, by the name the checker stores
    /// it under: `std.<module>.<name>`.
    pub fn stored(name: &str) -> Option<Extern> {
        Extern::from_name(name.strip_prefix("std.").unwrap_or(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_numbers_agree() {
        for &b in Builtin::ALL {
            assert_eq!(Builtin::from_name(b.name()), Some(b));
        }
        for &e in Extern::ALL {
            assert_eq!(Extern::from_name(e.name()), Some(e));
            assert_eq!(Extern::stored(&format!("std.{e}")), Some(e));
        }
        assert_eq!(Builtin::from_name("nope"), None);
        assert_eq!(Extern::stored("std.list.nope"), None);
    }
}
