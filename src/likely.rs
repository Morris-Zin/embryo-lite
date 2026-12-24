//! Finds goods by what people remember of a name: a part of it, a short form, a misspelling, or
//! Burmese and English mixed. The likeliest come first.
//!
//! Each product gets points for each word that was typed, and a word that few products have
//! counts more. Numbers are never guessed: a book for another grade, or its other volume, is
//! another product. The points are whole numbers, so the shops' computers, which use this file
//! too, put the goods in the same order as the server.

use std::cmp::Ordering;

use unicode_normalization::UnicodeNormalization;

/// What a word earns at most.
const FULL: i32 = 1000;
/// School books start with their grade, and kindergarten is 0.
const HIGHEST_GRADE: u32 = 12;
/// Longer texts are cut, because every word is compared with all goods.
const MOST_LETTERS: usize = 200;
const MOST_WORDS: usize = 12;
/// The words that a short name can stand for.
const MOST_MEANT: usize = 6;
/// Bits in the number that `near` counts with.
const LONGEST: usize = 64;
/// So few goods are searched before another core has begun.
const ONE_CORE: usize = 4000;

/// One product's name, brand and code, prepared for searching.
#[derive(Default)]
pub struct Goods {
    /// Letters from U+1000 to U+109F as one byte each, without spaces.
    burmese: Box<[u8]>,
    /// What the code begins with, because people use that as the maker's short name. Then the
    /// first letters of the English words, and then these words. A space stands between them.
    english: Box<str>,
    numbers: Box<[u32]>,
    grade: Option<u32>,
    code: Box<str>,
}

#[derive(PartialEq)]
enum Piece {
    Number(u32),
    English(String),
    Burmese(Vec<u8>),
}

enum Word {
    Grade(u32),
    Number(u32),
    English(String),
    Burmese(Burmese),
}

/// A word that was typed, and what else it can stand for.
struct Asked {
    word: Word,
    meaning: Vec<Word>,
}

struct Burmese {
    letters: Vec<u8>,
    /// At most `LONGEST`.
    long: usize,
    /// For each letter, the places where the word has it.
    places: Box<[u64; 256]>,
    /// The number that it stands for, if it names a volume.
    volume: Option<u32>,
}

impl Goods {
    pub fn new(code: &str, name: &str, brand: &str) -> Self {
        let code = code.to_lowercase();
        let maker: String = code.chars().take_while(char::is_ascii_alphabetic).collect();
        let (mut initials, mut english) = (String::new(), String::new());
        let (mut burmese, mut numbers, mut grade) = (Vec::new(), Vec::new(), None);
        for (at, piece) in pieces(name).into_iter().chain(pieces(brand)).enumerate() {
            match piece {
                Piece::Number(number) if at == 0 && number <= HIGHEST_GRADE => grade = Some(number),
                Piece::Number(number) => numbers.push(number),
                Piece::English(word) if at == 0 && word == "kg" => grade = Some(0),
                Piece::English(word) => {
                    initials.extend(word.chars().next());
                    english.push(' ');
                    english.push_str(&word);
                }
                Piece::Burmese(word) => burmese.extend(word),
            }
        }
        Self {
            burmese: burmese.into(),
            english: format!("{maker} {initials}{english}").into(),
            numbers: numbers.into(),
            grade,
            code: code.into(),
        }
    }

    /// A short name counts like the words it stands for, on average.
    fn earns(&self, asked: &Asked) -> i32 {
        let points = self.points(&asked.word);
        if asked.meaning.is_empty() {
            return points;
        }
        let meant: i32 = asked.meaning.iter().map(|word| self.points(word)).sum();
        points.max(meant / small(asked.meaning.len()))
    }

    fn points(&self, word: &Word) -> i32 {
        match word {
            Word::Grade(wanted) => match self.grade {
                Some(own) if own == *wanted => FULL,
                Some(_) => -2 * FULL,
                None if self.numbers.contains(wanted) => 700,
                None => 0,
            },
            Word::Number(wanted) => self.number(*wanted),
            Word::English(word) => self.english(word),
            Word::Burmese(word) => {
                let volume = word.volume.map_or(0, |volume| self.number(volume));
                near(word, &self.burmese).max(volume)
            }
        }
    }

    fn number(&self, wanted: u32) -> i32 {
        if self.numbers.contains(&wanted) || self.grade == Some(wanted) {
            FULL
        } else if self.numbers.is_empty() {
            0
        } else {
            -300
        }
    }

    fn english(&self, word: &str) -> i32 {
        let mut words = self.english.split(' ');
        let maker = words.next().unwrap_or_default();
        let initials = words.next().unwrap_or_default();
        if word.len() > 1 && maker == word {
            return FULL;
        }
        let best = words.map(|own| alike(word, own)).max().unwrap_or(0);
        if best < 900 && word.len() > 1 && initials.contains(word) {
            return 900;
        }
        best
    }
}

/// The best goods for the words, at most `most`, each with its place in `goods` and its points.
/// Beside each product stands its text from `text::search_text`: whatever contains all words as
/// typed is always a match. `short_names` are words and what they stand for. `order` decides
/// between goods with the same points.
pub fn find(
    goods: &[(&Goods, &str)],
    typed: &str,
    short_names: &[(String, String)],
    most: usize,
    order: impl Fn(usize, usize) -> Ordering,
) -> Vec<(usize, i32)> {
    let typed: String = typed.chars().take(MOST_LETTERS).collect();
    let typed = typed.as_str();
    let mut asked: Vec<Asked> = words(typed)
        .into_iter()
        .map(|word| Asked::new(word, short_names))
        .collect();
    // Nobody types so many short names at once. Without this they would take long to compare.
    let mut meant = 0;
    for asked in &mut asked {
        meant += asked.meaning.len();
        if meant > MOST_WORDS {
            asked.meaning.clear();
        }
    }
    let mut plain = crate::text::words(typed);
    plain.truncate(MOST_WORDS);
    if plain.is_empty() {
        return Vec::new();
    }
    let code = plain.concat();
    let code = Some(code).filter(|code| code.bytes().any(|byte| byte.is_ascii_digit()));
    // The longest word is in the fewest names, so it settles most of them.
    plain.sort_unstable_by_key(|word| std::cmp::Reverse(word.len()));
    let grades: Vec<u32> = (asked.iter())
        .filter_map(|asked| match &asked.word {
            Word::Grade(number) => Some(*number),
            Word::Number(number) if *number <= HIGHEST_GRADE => Some(*number),
            _ => None,
        })
        .collect();
    let words = asked.len();
    let earned = earned(goods, &asked);
    let mut sums = vec![0_i64; goods.len()];
    // Numbers and single letters alone say too little.
    let mut told = vec![false; goods.len()];
    let mut whole = 0;
    for (word, asked) in asked.iter().enumerate() {
        let points = || (earned.iter().skip(word).step_by(words)).copied();
        let weight = match asked.word {
            Word::Grade(_) => 300,
            Word::Number(_) => 200,
            _ => rarity(goods.len(), points()),
        };
        whole += weight;
        let telling = asked.word.tells();
        for (at, points) in points().enumerate() {
            sums[at] += weight * i64::from(points);
            told[at] |= telling && points > 0;
        }
    }
    let mut found: Vec<(usize, i32)> = Vec::new();
    for (at, (goods, text)) in goods.iter().enumerate() {
        let mut points = i32::try_from(sums[at] / whole.max(1)).unwrap_or(0);
        let contained = plain.iter().all(|word| text.contains(word.as_str()));
        if !contained && (points < 350 || !told[at]) {
            continue;
        }
        points -= goods.beside(&grades);
        if contained {
            points = points.max(550);
        }
        if let Some(code) = &code
            && goods.code.starts_with(code.as_str())
        {
            points += FULL;
        }
        found.push((at, points));
    }
    let best = found.iter().map(|(_, points)| *points).max().unwrap_or(0);
    found.retain(|(_, points)| *points * 2 > best.min(FULL));
    let by_points = |one: &(usize, i32), other: &(usize, i32)| {
        (other.1.cmp(&one.1)).then_with(|| order(one.0, other.0))
    };
    if most > 0 && found.len() > most {
        found.select_nth_unstable_by(most, by_points);
    }
    found.truncate(most);
    found.sort_unstable_by(by_points);
    found
}

/// What every product earns for the first word, for the second, and so on; then the next product.
/// A big catalogue is shared out between the processor's cores.
fn earned(goods: &[(&Goods, &str)], asked: &[Asked]) -> Vec<i32> {
    let earn = |goods: &[(&Goods, &str)]| -> Vec<i32> {
        (goods.iter())
            .flat_map(|(goods, _)| asked.iter().map(|asked| goods.earns(asked)))
            .collect()
    };
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let share = goods.len().div_ceil(cores.min(4)).max(ONE_CORE);
    let mut shares = goods.chunks(share);
    let first = shares.next().unwrap_or_default();
    std::thread::scope(|scope| {
        let others: Vec<_> = shares
            .map(|goods| scope.spawn(move || earn(goods)))
            .collect();
        let mut all = earn(first);
        for other in others {
            all.extend(other.join().expect("counting points never fails"));
        }
        all
    })
}

impl Goods {
    /// Points lost for what the name has beside the words that were typed.
    fn beside(&self, grades: &[u32]) -> i32 {
        let grade = match self.grade {
            Some(own) if !grades.is_empty() && !grades.contains(&own) => 250,
            Some(_) if grades.is_empty() => 30,
            _ => 0,
        };
        let long = self.burmese.len() + self.english.len();
        grade + small(long).min(100) + 10 * small(self.numbers.len())
    }
}

/// How much a word tells: a lot if few products have it.
fn rarity(all: usize, points: impl Iterator<Item = i32>) -> i64 {
    let having = points.filter(|points| *points > 600).count().max(1);
    let share = (all as f64 + 1.0) / (having as f64 + 1.0);
    ((share.ln() * 100.0) as i64).max(20)
}

fn small(number: usize) -> i32 {
    i32::try_from(number).unwrap_or(i32::MAX / 100)
}

fn words(typed: &str) -> Vec<Word> {
    let mut pieces: Vec<Piece> = Vec::new();
    for piece in self::pieces(typed) {
        // A number can come twice: as the grade and in the title.
        if matches!(piece, Piece::Number(_)) || !pieces.contains(&piece) {
            pieces.push(piece);
        }
    }
    pieces.truncate(MOST_WORDS);
    let several = pieces.len() > 1;
    let word = |(at, piece)| match piece {
        Piece::Number(number) if at == 0 && several && number <= HIGHEST_GRADE => {
            Word::Grade(number)
        }
        Piece::Number(number) => Word::Number(number),
        Piece::English(word) if at == 0 && word == "kg" => Word::Grade(0),
        Piece::English(word) => Word::English(word),
        Piece::Burmese(word) => Word::Burmese(Burmese::new(word)),
    };
    pieces.into_iter().enumerate().map(word).collect()
}

impl Word {
    fn tells(&self) -> bool {
        match self {
            Self::Grade(_) | Self::Number(_) => false,
            Self::English(word) => word.len() > 1,
            Self::Burmese(word) => word.long > 1,
        }
    }
}

impl Asked {
    fn new(word: Word, short_names: &[(String, String)]) -> Self {
        let same = |short: &str| match (&word, &pieces(short)[..]) {
            (Word::English(word), [Piece::English(short)]) => word == short,
            (Word::Burmese(word), [Piece::Burmese(short)]) => word.letters == *short,
            _ => false,
        };
        let meaning = short_names.iter().find(|(short, _)| same(short));
        Self {
            meaning: meaning.map_or_else(Vec::new, |(_, means)| words(means)),
            word,
        }
    }
}

/// Whether this can be a short name: one word in one kind of writing.
pub fn is_one_word(text: &str) -> bool {
    matches!(&pieces(text)[..], [Piece::English(_) | Piece::Burmese(_)])
}

/// Whether a short name can stand for this.
pub fn is_short_enough(means: &str) -> bool {
    means.chars().count() <= MOST_LETTERS && pieces(means).len() <= MOST_MEANT
}

impl Burmese {
    fn new(letters: Vec<u8>) -> Self {
        let mut places = Box::new([0; 256]);
        for (at, letter) in letters.iter().take(LONGEST).enumerate() {
            places[usize::from(*letter)] |= 1 << at;
        }
        let is = |names: [&str; 2]| names.iter().any(|name| self::letters(name) == letters);
        let volumes = [["ပတွဲ", "ပထမတွဲ"], ["ဒုတွဲ", "ဒုတိယတွဲ"], ["တတွဲ", "တတိယတွဲ"]];
        Self {
            long: letters.len().min(LONGEST),
            places,
            volume: (1..)
                .zip(volumes)
                .find(|(_, names)| is(*names))
                .map(|(number, _)| number),
            letters,
        }
    }
}

fn letters(burmese: &str) -> Vec<u8> {
    burmese.chars().filter_map(letter).collect()
}

/// A Burmese letter as one byte. Letters that sound or look alike become the same one, and marks
/// that are often left out are dropped.
fn letter(c: char) -> Option<u8> {
    let c = match c {
        // Tones, the mark that ends a syllable, stacking, the silent h, and full stops.
        '\u{1037}'..='\u{103A}' | '\u{103E}' | '\u{104A}' | '\u{104B}' => return None,
        'ဉ' | 'ဥ' => 'ည',
        '\u{102B}' => '\u{102C}',
        '\u{102E}' => '\u{102D}',
        '\u{1030}' => '\u{102F}',
        '\u{103C}' => '\u{103B}',
        'ဋ' => 'တ',
        'ဌ' => 'ထ',
        'ဍ' | 'ဎ' | 'ဓ' => 'ဒ',
        'ဏ' => 'န',
        'ဠ' => 'လ',
        'ဃ' => 'ဂ',
        'ဘ' => 'ဗ',
        'ဿ' => 'သ',
        c => c,
    };
    u8::try_from(u32::from(c).checked_sub(0x1000)?).ok()
}

/// Cuts text where the kind of writing changes, so `5set` is a number and a word.
fn pieces(text: &str) -> Vec<Piece> {
    let chars: Vec<char> = crate::text::clean(text)
        .nfkc()
        .flat_map(char::to_lowercase)
        .collect();
    let burmese = |c: char| matches!(c, '\u{1000}'..='\u{103F}' | '\u{104A}'..='\u{109F}');
    let mut found = Vec::new();
    // Whether the letter before belongs to the last piece.
    let mut joined = false;
    for (at, &c) in chars.iter().enumerate() {
        let next = chars.get(at + 1).copied().unwrap_or(' ');
        // The digit zero looks like the letter wa, and people type one for the other.
        let wa = c == '\u{1040}'
            && (burmese(next) || !next.is_numeric() && at > 0 && burmese(chars[at - 1]));
        let digit = match c {
            _ if wa => None,
            '\u{1040}'..='\u{1049}' => Some(u32::from(c) - 0x1040),
            c => c.to_digit(10),
        };
        let last = found.last_mut().filter(|_| joined);
        joined = true;
        if let Some(digit) = digit {
            match last {
                Some(Piece::Number(number)) => {
                    *number = number.saturating_mul(10).saturating_add(digit);
                }
                _ => found.push(Piece::Number(digit)),
            }
        } else if wa || burmese(c) {
            let letter = letter(if wa { 'ဝ' } else { c });
            match last {
                Some(Piece::Burmese(word)) => word.extend(letter),
                _ => found.push(Piece::Burmese(letter.into_iter().collect())),
            }
        } else if c.is_alphabetic() {
            match last {
                Some(Piece::English(word)) => word.push(c),
                _ => found.push(Piece::English(c.to_string())),
            }
        } else {
            joined = match last {
                // `Q/A` and `T&D` are typed as `QA` and `TD`.
                Some(Piece::English(word)) => word.len() == 1 && matches!(c, '/' | '&' | '.'),
                // A full stop stands for a tone mark in some names.
                Some(Piece::Burmese(_)) => c == '.',
                _ => false,
            };
        }
    }
    found.retain(|piece| !matches!(piece, Piece::Burmese(word) if word.is_empty()));
    found
}

fn alike(word: &str, own: &str) -> i32 {
    if own == word || own.strip_suffix('s') == Some(word) || word.strip_suffix('s') == Some(own) {
        return FULL;
    }
    if own.starts_with(word) {
        return 600 + 350 * small(word.len()) / small(own.len());
    }
    if own.len() > 2 && word.starts_with(own) {
        return 800;
    }
    if word.len() < 4 || own.len() < 4 {
        return 0;
    }
    let contained = if own.contains(word) { 700 } else { 0 };
    // More wrong letters than this earn nothing.
    let most = word.len() * 3 / 7;
    // Each letter that only one of them has is wrong. This is much quicker to see than the rest.
    let (typed, has) = (letters_in(word), letters_in(own));
    let wrong = (typed & !has).count_ones().max((has & !typed).count_ones());
    if word.len().abs_diff(own.len()) > most || wrong as usize > most {
        return contained;
    }
    let points = FULL - 1400 * small(apart(word.as_bytes(), own.as_bytes())) / small(word.len());
    contained.max(if points < 400 { 0 } else { points })
}

/// One bit for each letter from a to z.
fn letters_in(word: &str) -> u32 {
    (word.bytes().filter(u8::is_ascii_lowercase)).fold(0, |has, c| has | 1 << (c - b'a'))
}

/// How many letters have to be changed, added, left out, or swapped with the next one. Only the
/// first 32 count.
fn apart(one: &[u8], other: &[u8]) -> usize {
    let (one, other) = (&one[..one.len().min(32)], &other[..other.len().min(32)]);
    let mut before = [0_usize; 33];
    let mut last: [usize; 33] = std::array::from_fn(|at| at);
    for (row, a) in one.iter().enumerate() {
        let mut now = [row + 1; 33];
        for (at, b) in other.iter().enumerate() {
            let change = last[at] + usize::from(a != b);
            now[at + 1] = change.min(last[at + 1] + 1).min(now[at] + 1);
            if row > 0 && at > 0 && *a == other[at - 1] && one[row - 1] == *b {
                now[at + 1] = now[at + 1].min(before[at - 1] + 1);
            }
        }
        before = last;
        last = now;
    }
    last[other.len()]
}

/// How well a word fits its best place in the name. Myers' way: the bits of `up` and `down` say
/// how each row of the usual table differs from the one above, so a letter takes one step.
fn near(word: &Burmese, name: &[u8]) -> i32 {
    if word.long == 0 {
        return 0;
    }
    let last = 1_u64 << (word.long - 1);
    let (mut up, mut down) = (!0_u64, 0_u64);
    let (mut wrong, mut least) = (word.long, word.long);
    for letter in name {
        let same = word.places[usize::from(*letter)] | down;
        let across = ((same & up).wrapping_add(up) ^ up) | same;
        let more = down | !(across | up);
        let less = up & across;
        wrong += usize::from(more & last != 0);
        wrong -= usize::from(less & last != 0);
        least = least.min(wrong);
        up = (less << 1) | !(same | (more << 1));
        down = (more << 1) & same;
    }
    let fits = FULL * small(word.long - least) / small(word.long);
    if fits < 600 { 0 } else { fits * fits / FULL }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOODS: [(&str, &str, &str); 14] = [
        ("RB0001", "5 River Bend Math", ""),
        ("RB0002", "6 River Bend Math", ""),
        ("RB0003", "6 River Bend Science", ""),
        ("RB0004", "6 River Bend Science 5 Sets", ""),
        ("PN0001", "ဘောပင် အပြာ", "Sunrise"),
        ("PN0002", "ဘောပင် အနီ", "Sunrise"),
        ("ST0001", "ဝါဝါ ပုံပြင် (1)", ""),
        ("ST0002", "၀ါ၀ါပုံပြင် ( 2 )", ""),
        ("ST0003", "ပုံပြင်များ ပ တွဲ", ""),
        ("NB0001", "Notebook 80 pages", "Q/A"),
        ("NB0002", "Notebook 120 pages", ""),
        ("KG0001", "KG ရုပ်ပုံ စာအုပ်", ""),
        ("ZZ1200", "ပေတံ", ""),
        ("ZZ1201", "ခဲဖျက်", ""),
    ];

    fn codes(typed: &str, short_names: &[(&str, &str)]) -> Vec<&'static str> {
        let own = |text: &str| text.to_owned();
        let short_names: Vec<(String, String)> = (short_names.iter())
            .map(|(short, means)| (own(short), own(means)))
            .collect();
        let goods: Vec<(Goods, String)> = GOODS
            .iter()
            .map(|(code, name, brand)| {
                let text = crate::text::search_text([*name, code, brand]);
                (Goods::new(code, name, brand), text)
            })
            .collect();
        let goods: Vec<(&Goods, &str)> = (goods.iter())
            .map(|(goods, text)| (goods, text.as_str()))
            .collect();
        find(&goods, typed, &short_names, 30, |one, other| {
            one.cmp(&other)
        })
        .into_iter()
        .map(|(at, _)| GOODS[at].0)
        .collect()
    }

    #[test]
    fn half_remembered_names_bring_the_right_goods_first() {
        for (typed, code) in [
            ("6 rb math", "RB0002"),
            ("5 math", "RB0001"),
            ("rb 6 science", "RB0003"),
            ("6 river sciense", "RB0003"),
            ("6 rb sci 5set", "RB0004"),
            ("notbook 120", "NB0002"),
            ("ntoebook 80", "NB0001"),
            ("qa note", "NB0001"),
            // Another vowel, a missing tone mark, and the brand.
            ("ဘိုပင် ပြာ", "PN0001"),
            ("sunrise နီ", "PN0002"),
            // The digit zero for the letter wa, in the name or in what is typed.
            ("ဝါဝါ ၂", "ST0002"),
            ("၀ါ၀ါ 1", "ST0001"),
            ("ပုံပြင် ဒုတွဲ", "ST0002"),
            ("kg စာအုပ်", "KG0001"),
            ("zz1201", "ZZ1201"),
        ] {
            assert_eq!(codes(typed, &[]).first(), Some(&code), "{typed}");
        }
    }

    #[test]
    fn a_short_name_stands_for_its_words() {
        assert_eq!(codes("6 mth", &[("mth", "math")])[0], "RB0002");
        assert_eq!(
            codes("ရောင်", &[("ရောင်", "sunrise ဘောပင်")]),
            ["PN0002", "PN0001"]
        );
        assert!(codes("wxyz", &[("mth", "math")]).is_empty());
        assert!(is_one_word("rb") && is_one_word("တစ်"));
        assert!(!is_one_word("r b") && !is_one_word("5") && !is_one_word("rb5"));
    }

    #[test]
    fn a_long_text_gives_few_words() {
        let all: String = (b'a'..=b'z')
            .map(|c| format!("{0}{0} ", c as char))
            .collect();
        assert_eq!(words(&all).len(), MOST_WORDS);
        assert_eq!(words(&"rb ".repeat(500)).len(), 1);
        // What comes after the first letters does not count, and nothing takes long.
        let long = format!("rb math {}", "x".repeat(30_000));
        assert_eq!(
            codes(&long, &[]),
            codes(&format!("rb math {}", "x".repeat(192)), &[])
        );
        assert!(is_short_enough("River Bend") && !is_short_enough("a b c d e f g"));
        assert!(!is_short_enough(&"x".repeat(201)));
    }

    #[test]
    fn whatever_contains_every_word_is_found() {
        for typed in [
            "r",
            "00",
            "မ",
            "1",
            "bend math",
            "ပုံ",
            "e",
            "120",
            "zz12",
            "sun ပင်",
        ] {
            let words = crate::text::words(typed);
            let found = codes(typed, &[]);
            for (code, name, brand) in GOODS {
                let text = crate::text::search_text([name, code, brand]);
                if words.iter().all(|word| text.contains(word.as_str())) {
                    assert!(found.contains(&code), "{typed}: {code}");
                }
            }
        }
    }

    #[test]
    fn the_best_place_is_the_one_with_the_fewest_wrong_letters() {
        let mut seed = 5_u64;
        let mut random = |below: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) % below
        };
        for _ in 0..3000 {
            let mut some = |most: u64| -> Vec<u8> {
                let long = random(most) + 1;
                (0..long)
                    .map(|_| u8::try_from(random(4)).unwrap())
                    .collect()
            };
            let (word, name) = (some(70), some(90));
            let word = &word[..word.len().min(LONGEST)];
            // The usual table, where a match may begin and end anywhere in the name.
            let mut row = vec![0; name.len() + 1];
            for letter in word {
                let mut corner = row[0];
                row[0] += 1;
                for (at, own) in name.iter().enumerate() {
                    let change = corner + usize::from(letter != own);
                    corner = row[at + 1];
                    row[at + 1] = change.min(corner + 1).min(row[at] + 1);
                }
            }
            let least = row.into_iter().min().unwrap();
            let fits = FULL * small(word.len() - least) / small(word.len());
            let points = if fits < 600 { 0 } else { fits * fits / FULL };
            assert_eq!(near(&Burmese::new(word.to_vec()), &name), points);
        }
    }

    #[test]
    fn no_text_breaks_it() {
        let texts = [
            "",
            " ",
            "&",
            "a&",
            "&a",
            "၀",
            "၀၀",
            "့",
            "့့ 5",
            "999999999999999",
            "0",
            "13 a",
            "é",
            "ｋｇ",
            "ﬁ",
            "🙂",
            "\u{200b}",
            "a/b/c",
            "က.ခ",
            "5၅five",
        ];
        for one in texts {
            for other in texts {
                let goods = Goods::new(one, other, one);
                let text = crate::text::search_text([other, one, one]);
                find(&[(&goods, &text)], one, &[], 1, |_, _| Ordering::Equal);
                find(&[(&goods, &text)], other, &[], 0, |_, _| Ordering::Equal);
            }
        }
    }
}
