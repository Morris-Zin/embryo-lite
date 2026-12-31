//! Finds goods by what people remember of a name: a part of it, a short form, a misspelling, or
//! Burmese and English mixed. The likeliest come first.
//!
//! Each product gets points for each word that was typed, and a word that few products have
//! counts more. Numbers are never guessed: a book for another grade, or its other volume, is
//! another product. The points are whole numbers, so the shops' computers, which use this file
//! too, put the goods in the same order as the server.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use unicode_normalization::UnicodeNormalization;

/// What a word earns at most.
const FULL: i32 = 1000;
/// Numbers carry the same weight even when they are common.
const NUMBER_WEIGHT: i32 = 200;
const OTHER_NUMBER: i32 = -300;
const MINIMUM: i32 = 350;
/// School books start with their grade, and kindergarten is 0.
const HIGHEST_GRADE: u32 = 12;
/// Longer texts are cut, because every word is compared with all goods.
const MOST_LETTERS: usize = 200;
const MOST_WORDS: usize = 12;
/// The words that a short name can stand for.
const MOST_MEANT: usize = 6;
/// With more wrong letters, a Burmese word is another one.
const WORST_FIT: i32 = 600;
/// Bits in the number that `near` counts with.
const LONGEST: usize = 64;

/// One product. `text` is what `text::search_text` makes of the name, the code and the brand.
pub struct Goods<'a> {
    pub code: &'a str,
    pub name: &'a str,
    pub brand: &'a str,
    pub text: &'a str,
}

/// Working room for one order, bound to one shelf, visibility and set of short names.
/// The reader discards it with the database snapshot.
#[derive(Default)]
pub struct Scores {
    shown: Vec<bool>,
    all: usize,
    short_names: Vec<(Piece, String)>,
    /// Points for the words other than a varying product number.
    previous: Option<Vec<Asked>>,
    /// One bit per product that can qualify by points, without an exact text match.
    candidates: Vec<u64>,
    /// A single word keeps its raw points instead of a second, weighted copy.
    single_weight: Option<i32>,
    weight: i32,
    common: i32,
    number_penalty: i32,
    matching: Vec<u64>,
    sums: Vec<i32>,
    earned: Vec<i32>,
    meant: Vec<i32>,
    part: Vec<i32>,
}

/// All goods, prepared for searching. Many names share their words, so each word is kept once,
/// with the goods that have it, and compared once.
#[derive(Default)]
pub struct Shelf {
    /// See `Goods`.
    texts: Texts,
    /// The same, to see quickly what a text cannot contain.
    traces: Vec<[u64; 192]>,
    codes: Texts,
    grades: Vec<Option<u8>>,
    /// Points that goods lose for a long name and for each number in it.
    long: Vec<i32>,
    /// Whether the name has a number that is not its grade.
    numbered: Vec<bool>,
    numbers: Having<u32>,
    english: Having<Box<str>>,
    /// The letters that each English word has, as `letters_in` gives them.
    letters: Vec<u32>,
    /// What the code begins with, because people use that as the maker's short name.
    makers: Having<Box<str>>,
    /// The first letters of the English words in a name.
    initials: Having<Box<str>>,
    /// Whole names in Burmese.
    burmese: Having<Name>,
    /// Their letters, one name after another.
    names: Vec<u8>,
}

/// The Burmese part of a name: letters from U+1000 to U+109F as one byte each, without spaces.
struct Name {
    end: usize,
    /// How many letters it begins with that the name before it has too.
    shared: usize,
    /// The letters it has, as `has_letter` gives them.
    has: u64,
}

/// Texts one after another, with the place where each one ends.
#[derive(Default)]
struct Texts {
    all: String,
    ends: Vec<usize>,
}

impl Texts {
    fn push(&mut self, text: &str) {
        self.all.push_str(text);
        self.ends.push(self.all.len());
    }

    fn get(&self, at: usize) -> &str {
        let start = at.checked_sub(1).map_or(0, |before| self.ends[before]);
        &self.all[start..self.ends[at]]
    }
}

/// Different things that names have, in order, and which goods have each.
struct Having<T> {
    things: Vec<T>,
    /// The goods that have the first one, those that have the second, and so on.
    goods: Vec<u32>,
    ends: Vec<usize>,
}

impl<T> Default for Having<T> {
    fn default() -> Self {
        Self {
            things: Vec::new(),
            goods: Vec::new(),
            ends: Vec::new(),
        }
    }
}

impl<T> Having<T> {
    fn goods(&self, place: usize) -> impl ExactSizeIterator<Item = usize> {
        let start = place.checked_sub(1).map_or(0, |before| self.ends[before]);
        let goods = &self.goods[start..self.ends[place]];
        goods.iter().map(|goods| *goods as usize)
    }
}

impl<T: Ord> Having<T> {
    fn new(mut pairs: Vec<(T, u32)>) -> Self {
        pairs.sort_unstable();
        pairs.dedup();
        let mut having = Self {
            goods: Vec::with_capacity(pairs.len()),
            ..Self::default()
        };
        for (thing, goods) in pairs {
            if having.things.last() == Some(&thing) {
                having.ends.pop();
            } else {
                having.things.push(thing);
            }
            having.goods.push(goods);
            having.ends.push(having.goods.len());
        }
        having.things.shrink_to_fit();
        having.ends.shrink_to_fit();
        having
    }

    fn with(&self, thing: &T) -> impl Iterator<Item = usize> {
        let place = self.things.binary_search(thing).ok();
        place.into_iter().flat_map(|place| self.goods(place))
    }
}

/// Which letters a text has, and which stand side by side. Several can share a bit, so this only
/// ever tells that a text does not contain another one. That settles nearly all of them.
#[derive(Clone, Copy, Default)]
struct Traces {
    single: u64,
    pairs: [u64; 2],
}

impl Traces {
    fn add(&mut self, text: &str) {
        let mut before = None;
        for c in text.chars().map(u32::from) {
            self.single |= 1 << (c % 64);
            if let Some(before) = before.replace(c) {
                let bit = before.wrapping_mul(37).wrapping_add(c) % 128;
                self.pairs[(bit / 64) as usize] |= 1 << (bit % 64);
            }
        }
    }

    /// The low 64 positions represent single letters and the next 128 pairs.
    fn bits(&self) -> impl Iterator<Item = usize> {
        [self.single, self.pairs[0], self.pairs[1]]
            .into_iter()
            .enumerate()
            .flat_map(|(block, bits)| set_bits(bits).map(move |bit| block * 64 + bit))
    }
}

fn set_bits(mut bits: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if bits == 0 {
            return None;
        }
        let bit = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        Some(bit)
    })
}

#[derive(PartialEq)]
enum Piece {
    Number(u32),
    English(String),
    Burmese(Vec<u8>),
}

#[derive(PartialEq)]
enum Word {
    Grade(u32),
    Number(u32),
    English(String),
    Burmese(Burmese),
}

/// A word that was typed, and what else it can stand for.
#[derive(PartialEq)]
struct Asked {
    word: Word,
    meaning: Vec<Word>,
}

#[derive(PartialEq)]
struct Burmese {
    letters: Vec<u8>,
    /// At most `LONGEST`.
    long: usize,
    /// For each letter, the places where the word has it.
    places: Box<[u64; 256]>,
    /// The same for the letters it has, each as `has_letter` gives it.
    own: Vec<(u64, u64)>,
    /// The number that it stands for, if it names a volume.
    volume: Option<u32>,
}

/// Group repeated words while reading. Even a maker on every product
/// needs just one string, rather than a copy per product before sorting.
#[derive(Default)]
struct Words(BTreeMap<Box<str>, Vec<u32>>);

impl Words {
    fn add(&mut self, word: String, at: u32) {
        if let Some(goods) = self.0.get_mut(word.as_str()) {
            if goods.last() != Some(&at) {
                goods.push(at);
            }
        } else {
            self.0.insert(word.into(), vec![at]);
        }
    }

    fn finish(self) -> Having<Box<str>> {
        let mut found = Having {
            things: Vec::with_capacity(self.0.len()),
            goods: Vec::with_capacity(self.0.values().map(Vec::len).sum()),
            ends: Vec::with_capacity(self.0.len()),
        };
        for (word, goods) in self.0 {
            found.things.push(word);
            found.goods.extend(goods);
            found.ends.push(found.goods.len());
        }
        found
    }
}

/// What goods have, each with the place of the goods, until it is sorted.
#[derive(Default)]
struct Parts {
    numbers: Vec<(u32, u32)>,
    english: Words,
    makers: Words,
    initials: Words,
    burmese: Vec<(Box<[u8]>, u32)>,
}

#[derive(Default)]
pub struct Builder {
    shelf: Shelf,
    parts: Parts,
}

impl Builder {
    pub fn push(&mut self, goods: Goods<'_>) {
        self.shelf.add(&goods, &mut self.parts);
    }

    pub fn finish(self) -> Shelf {
        let Self { mut shelf, parts } = self;
        // Give back spare capacity before allocating the posting lists.
        for texts in [&mut shelf.texts, &mut shelf.codes] {
            texts.all.shrink_to_fit();
            texts.ends.shrink_to_fit();
        }
        shelf.traces.shrink_to_fit();
        shelf.grades.shrink_to_fit();
        shelf.long.shrink_to_fit();
        shelf.numbered.shrink_to_fit();
        shelf.numbers = Having::new(parts.numbers);
        shelf.makers = parts.makers.finish();
        shelf.initials = parts.initials.finish();
        shelf.english = parts.english.finish();
        shelf.letters = (shelf.english.things.iter())
            .map(|word| letters_in(word))
            .collect();
        shelf.keep_names(Having::new(parts.burmese));
        shelf.names.shrink_to_fit();
        shelf
    }
}

impl Shelf {
    #[allow(dead_code, reason = "Used by web/search and tests")]
    pub fn new<'a>(goods: impl IntoIterator<Item = Goods<'a>>) -> Self {
        let mut builder = Builder::default();
        for goods in goods {
            builder.push(goods);
        }
        builder.finish()
    }

    fn add(&mut self, goods: &Goods, parts: &mut Parts) {
        let at = self.grades.len() as u32;
        let mut traces = Traces::default();
        traces.add(goods.text);
        // Keep each trace bit for 64 neighbouring products together. Intersecting
        // these masks rules out entire groups without looking at individual texts.
        if at.is_multiple_of(64) {
            self.traces.push([0; 192]);
        }
        let group = &mut self.traces[at as usize / 64];
        for bit in traces.bits() {
            group[bit] |= 1 << (at % 64);
        }
        self.texts.push(goods.text);
        let code = goods.code.to_lowercase();
        self.codes.push(&code);
        let maker: String = code.chars().take_while(char::is_ascii_alphabetic).collect();
        let (mut initials, mut burmese) = (String::new(), Vec::new());
        let (mut numbers, mut grade) = (0, None);
        // A space stands between the maker, the initials and the words.
        let mut english = maker.len() + 1;
        for (place, piece) in pieces(goods.name)
            .into_iter()
            .chain(pieces(goods.brand))
            .enumerate()
        {
            match piece {
                Piece::Number(number) if place == 0 && number <= HIGHEST_GRADE => {
                    grade = u8::try_from(number).ok();
                }
                Piece::Number(number) => {
                    numbers += 1;
                    parts.numbers.push((number, at));
                }
                Piece::English(word) if place == 0 && word == "kg" => grade = Some(0),
                Piece::English(word) => {
                    let first = word.chars().next();
                    english += word.len() + 1 + first.map_or(0, char::len_utf8);
                    initials.extend(first);
                    parts.english.add(word, at);
                }
                Piece::Burmese(word) => burmese.extend(word),
            }
        }
        (self.long).push(small(burmese.len() + english).min(100) + 10 * small(numbers));
        self.numbered.push(numbers > 0);
        self.grades.push(grade);
        if maker.len() > 1 {
            parts.makers.add(maker, at);
        }
        if !initials.is_empty() {
            parts.initials.add(initials, at);
        }
        if !burmese.is_empty() {
            parts.burmese.push((burmese.into(), at));
        }
    }

    fn keep_names(&mut self, names: Having<Box<[u8]>>) {
        self.burmese.things.reserve_exact(names.things.len());
        let mut before: &[u8] = &[];
        for name in &names.things {
            self.names.extend(name);
            let same = |(own, other): &(&u8, &u8)| own == other;
            self.burmese.things.push(Name {
                end: self.names.len(),
                shared: name.iter().zip(before).take_while(same).count(),
                has: name.iter().fold(0, |has, own| has | has_letter(*own)),
            });
            before = name;
        }
        (self.burmese.goods, self.burmese.ends) = (names.goods, names.ends);
    }

    pub fn len(&self) -> usize {
        self.grades.len()
    }

    /// What each product earns for a word. A short name counts like the words it stands for, on
    /// average.
    fn earned(&self, asked: &Asked, scores: &mut Scores) {
        scores.earned.resize(self.len(), 0);
        self.points(&asked.word, &mut scores.earned);
        if asked.meaning.is_empty() {
            return;
        }
        scores.meant.clear();
        scores.meant.resize(self.len(), 0);
        scores.part.resize(self.len(), 0);
        for word in &asked.meaning {
            self.points(word, &mut scores.part);
            for (sum, points) in scores.meant.iter_mut().zip(&scores.part) {
                *sum += points;
            }
        }
        let count = small(asked.meaning.len());
        for (points, meant) in scores.earned.iter_mut().zip(&scores.meant) {
            *points = (*points).max(meant / count);
        }
    }

    fn points(&self, word: &Word, points: &mut [i32]) {
        match word {
            Word::Grade(wanted) => self.of_grade(*wanted, points),
            Word::Number(wanted) => self.with_number(*wanted, points),
            Word::English(word) => self.with_english(word, points),
            Word::Burmese(word) => self.with_burmese(word, points),
        }
    }

    fn of_grade(&self, wanted: u32, points: &mut [i32]) {
        let initial = self.grades.iter().map(|grade| match grade {
            Some(own) if u32::from(*own) == wanted => FULL,
            Some(_) => -2 * FULL,
            None => 0,
        });
        for (out, value) in points.iter_mut().zip(initial) {
            *out = value;
        }
        for at in self.numbers.with(&wanted) {
            if self.grades[at].is_none() {
                points[at] = 700;
            }
        }
    }

    fn with_number(&self, wanted: u32, points: &mut [i32]) {
        for (point, &numbered) in points.iter_mut().zip(&self.numbered) {
            *point = if numbered { OTHER_NUMBER } else { 0 };
        }
        if wanted <= HIGHEST_GRADE {
            for (point, grade) in points.iter_mut().zip(&self.grades) {
                if grade.is_some_and(|own| u32::from(own) == wanted) {
                    *point = FULL;
                }
            }
        }
        self.numbers.with(&wanted).for_each(|at| points[at] = FULL);
    }

    fn with_english(&self, word: &str, points: &mut [i32]) {
        points.fill(0);
        let typed = letters_in(word);
        for (place, (own, letters)) in self.english.things.iter().zip(&self.letters).enumerate() {
            if is_unlike(word, typed, *letters) {
                continue;
            }
            let earned = alike(word, own);
            if earned > 0 {
                let goods = self.english.goods(place);
                goods.for_each(|at| points[at] = points[at].max(earned));
            }
        }
        if word.len() > 1 {
            for (place, own) in self.initials.things.iter().enumerate() {
                if own.len() >= word.len() && own.contains(word) {
                    let goods = self.initials.goods(place);
                    goods.for_each(|at| points[at] = points[at].max(900));
                }
            }
            self.makers
                .with(&word.into())
                .for_each(|at| points[at] = FULL);
        }
    }

    fn with_burmese(&self, word: &Burmese, points: &mut [i32]) {
        // The number of a volume counts as well as its name.
        if let Some(volume) = word.volume {
            self.with_number(volume, points);
            points
                .iter_mut()
                .for_each(|points| *points = (*points).max(0));
        } else {
            points.fill(0);
        }
        let mut fitting = Fitting::new(word);
        let (mut start, mut same) = (0, usize::MAX);
        for (place, name) in self.burmese.things.iter().enumerate() {
            let letters = &self.names[start..name.end];
            start = name.end;
            // The names in between that were left out can differ earlier.
            same = same.min(name.shared);
            if word.is_unlike(name.has) {
                continue;
            }
            let earned = fitting.near(letters, same);
            same = usize::MAX;
            if earned > 0 {
                let goods = self.burmese.goods(place);
                goods.for_each(|at| points[at] = points[at].max(earned));
            }
        }
    }

    /// The best goods for the words, at most `most`, each with its place on the shelf and its
    /// points. Only those that `shown` names count. Whatever contains all words as typed is
    /// always a match. `short_names` are words and what they stand for. `order` decides between
    /// goods with the same points.
    #[allow(dead_code, reason = "Used by web/search and tests")]
    pub fn find(
        &self,
        typed: &str,
        short_names: &[(String, String)],
        most: usize,
        shown: impl Fn(usize) -> bool,
        order: impl Fn(usize, usize) -> Ordering,
    ) -> Vec<(usize, i32)> {
        self.find_with(
            typed,
            short_names,
            most,
            shown,
            order,
            &mut Scores::default(),
        )
    }

    #[allow(dead_code, reason = "Used by web/search and tests")]
    fn find_with(
        &self,
        typed: &str,
        short_names: &[(String, String)],
        most: usize,
        shown: impl Fn(usize) -> bool,
        order: impl Fn(usize, usize) -> Ordering,
        scores: &mut Scores,
    ) -> Vec<(usize, i32)> {
        self.begin(short_names, shown, scores);
        self.in_order(typed, most, order, scores)
    }

    pub fn order(&self, short_names: &[(String, String)], shown: impl Fn(usize) -> bool) -> Scores {
        let mut scores = Scores::default();
        self.begin(short_names, shown, &mut scores);
        scores
    }

    fn begin(
        &self,
        short_names: &[(String, String)],
        shown: impl Fn(usize) -> bool,
        scores: &mut Scores,
    ) {
        scores.previous = None;
        scores.weight = 0;
        scores.sums.clear();
        scores.shown.clear();
        scores.shown.extend((0..self.len()).map(shown));
        scores.all = scores.shown.iter().filter(|v| **v).count();
        // Compare the normalized forms in their original order. Different
        // spellings can mean the same thing, and the first still wins.
        scores.short_names.clear();
        for (short, means) in short_names {
            let mut words = pieces(short).into_iter();
            if let (Some(word), None) = (words.next(), words.next()) {
                scores.short_names.push((word, means.clone()));
            }
        }
    }

    pub fn in_order(
        &self,
        typed: &str,
        most: usize,
        order: impl Fn(usize, usize) -> Ordering,
        scores: &mut Scores,
    ) -> Vec<(usize, i32)> {
        let typed: String = typed.chars().take(MOST_LETTERS).collect();
        let typed = typed.as_str();
        let mut asked: Vec<Asked> = words(typed)
            .into_iter()
            .map(|word| Asked::new(word, &scores.short_names))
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
        if plain.is_empty() || most == 0 {
            return Vec::new();
        }
        let code = plain.concat();
        let code = Some(code).filter(|code| code.bytes().any(|byte| byte.is_ascii_digit()));
        let grades: Vec<u32> = (asked.iter())
            .filter_map(|asked| match &asked.word {
                Word::Grade(number) => Some(*number),
                Word::Number(number) if *number <= HIGHEST_GRADE => Some(*number),
                _ => None,
            })
            .collect();
        let (whole, numbered) = self.line(asked, scores);
        let mut traces = Traces::default();
        plain.iter().for_each(|word| traces.add(word));
        let by_points = |one: &(usize, i32), other: &(usize, i32)| {
            (other.1.cmp(&one.1)).then_with(|| order(one.0, other.0))
        };
        let mut found = Vec::with_capacity(most.min(self.len()));
        let mut cutoff = None;
        let bits: Vec<_> = traces.bits().collect();
        // Each word can contribute at most FULL. For common words with
        // little weight, nothing without the number can qualify by points.
        // Exact text matches are still considered regardless of points.
        let need_number = scores.weight * FULL < whole * MINIMUM;
        let (sums, scale) = match scores.single_weight {
            Some(weight) => (&scores.earned, weight),
            None => (&scores.sums, 1),
        };
        for (group, mask) in self.traces.iter().enumerate() {
            let mut possible = !0;
            for bit in &bits {
                possible &= mask[*bit];
                if possible == 0 {
                    break;
                }
            }
            let matched = if numbered { scores.matching[group] } else { 0 };
            let candidates = if need_number {
                possible | (matched & scores.candidates[group])
            } else {
                possible | scores.candidates[group]
            };
            for bit in set_bits(candidates) {
                let at = group * 64 + bit;
                if at >= self.len() || !scores.shown[at] {
                    continue;
                }
                let mut sum = sums.get(at).copied().unwrap_or(0) * scale + scores.common
                    - i32::from(self.numbered[at]) * scores.number_penalty;
                if numbered {
                    if matched & (1 << bit) != 0 {
                        sum += NUMBER_WEIGHT * FULL;
                    } else if self.numbered[at] {
                        sum += NUMBER_WEIGHT * OTHER_NUMBER;
                    }
                }
                let qualifies =
                    (scores.candidates[group] & (1 << bit) != 0) && sum >= MINIMUM * whole;
                let can_contain = possible & (1 << bit) != 0;
                if !qualifies && !can_contain {
                    continue;
                }
                let mut points = sum / whole - self.beside(at, &grades);
                if !qualifies || points < 550 {
                    // Containment can only lift this score to 550. Avoid checking
                    // the full text when even that would miss the cut.
                    if code.is_none()
                        && cutoff
                            .is_some_and(|last| !by_points(&(at, points.max(550)), &last).is_lt())
                    {
                        continue;
                    }
                    let contained = can_contain && {
                        let text = self.texts.get(at);
                        plain.iter().all(|word| text.contains(word.as_str()))
                    };
                    if contained {
                        points = points.max(550);
                    } else if !qualifies {
                        continue;
                    }
                }
                if let Some(code) = &code
                    && self.codes.get(at).starts_with(code.as_str())
                {
                    points += FULL;
                }
                if cutoff.is_some_and(|last| !by_points(&(at, points), &last).is_lt()) {
                    continue;
                }
                found.push((at, points));
                if found.len() == most.saturating_mul(2) {
                    let (_, last, _) = found.select_nth_unstable_by(most - 1, by_points);
                    cutoff = Some(*last);
                    found.truncate(most);
                }
            }
        }
        let best = found.iter().map(|(_, points)| *points).max().unwrap_or(0);
        found.retain(|(_, points)| *points * 2 > best.min(FULL));
        if found.len() > most {
            found.select_nth_unstable_by(most, by_points);
            found.truncate(most);
        }
        found.sort_unstable_by(by_points);
        found
    }

    /// Total weight of this line, and whether one number was scored separately.
    fn line(&self, mut asked: Vec<Asked>, scores: &mut Scores) -> (i32, bool) {
        // A number above the highest grade is worth FULL on products
        // listed under it, -300 on other numbered products and zero elsewhere.
        // Leave it out of the shared work so a series of titles differing
        // only by number needs only one pass over the vocabulary.
        let number = asked
            .iter()
            .enumerate()
            .rev()
            .find_map(|(at, a)| match a.word {
                Word::Number(n) if n > HIGHEST_GRADE => Some((at, n)),
                _ => None,
            });
        if let Some((at, _)) = number {
            asked.remove(at);
        }
        if scores.previous.as_ref() != Some(&asked) {
            self.score(&asked, scores);
            scores.previous = Some(asked);
        }
        let mut whole = scores.weight;
        if let Some((_, n)) = number {
            whole += NUMBER_WEIGHT;
            scores.matching.clear();
            scores.matching.resize(self.traces.len(), 0);
            for at in self.numbers.with(&n) {
                scores.matching[at / 64] |= 1 << (at % 64);
            }
        }
        (whole.max(1), number.is_some())
    }

    fn score(&self, asked: &[Asked], scores: &mut Scores) {
        scores.sums.clear();
        scores.single_weight = None;
        scores.candidates.clear();
        scores.candidates.resize(self.traces.len(), 0);
        if asked.len() > 1 {
            scores.sums.resize(self.len(), 0);
        }
        let mut whole = 0;
        scores.common = 0;
        let mut all_told = false;
        scores.number_penalty = 0;
        let single = asked.len() == 1;
        for asked in asked {
            // Any further number above the grades can only occur in the number
            // index. Credit those entries now and apply the common penalty
            // in the final pass, instead of scoring every product twice.
            if let Word::Number(number) = asked.word
                && number > HIGHEST_GRADE
            {
                scores.sums.resize(self.len(), 0);
                whole += NUMBER_WEIGHT;
                scores.number_penalty -= NUMBER_WEIGHT * OTHER_NUMBER;
                for at in self.numbers.with(&number) {
                    scores.sums[at] += NUMBER_WEIGHT * (FULL - OTHER_NUMBER);
                }
                continue;
            }
            // When every product has the word (often the same brand), none
            // can earn more than the exact match. Add it once for the shelf.
            if let Word::English(word) = &asked.word
                && let Ok(place) = self
                    .english
                    .things
                    .binary_search_by(|own| (**own).cmp(word))
                && self.english.goods(place).len() == self.len()
            {
                let weight = rarity(scores.all, scores.all);
                whole += weight;
                scores.common += weight * FULL;
                all_told |= asked.word.tells();
                continue;
            }
            self.earned(asked, scores);
            let earned = &scores.earned;
            let weight = match asked.word {
                Word::Grade(_) => 300,
                Word::Number(_) => NUMBER_WEIGHT,
                _ => {
                    let having = |(points, shown): &(&i32, &bool)| **points > 600 && **shown;
                    rarity(
                        scores.all,
                        earned.iter().zip(&scores.shown).filter(having).count(),
                    )
                }
            };
            whole += weight;
            // Numbers and single letters alone say too little. Keep the union
            // of positive matches for the other words, even on numbered lines.
            if !all_told && asked.word.tells() {
                for (mask, group) in scores.candidates.iter_mut().zip(earned.chunks(64)) {
                    *mask |= positive(group);
                }
            }
            if single {
                scores.single_weight = Some(weight);
            } else {
                for (sum, &points) in scores.sums.iter_mut().zip(earned) {
                    *sum += weight * points;
                }
            }
        }
        if all_told {
            scores.candidates.fill(!0);
        }
        scores.weight = whole;
    }

    /// Points lost for what the name has beside the words that were typed.
    fn beside(&self, at: usize, grades: &[u32]) -> i32 {
        let grade = match self.grades[at] {
            Some(own) if !grades.is_empty() && !grades.contains(&own.into()) => 250,
            Some(_) if grades.is_empty() => 30,
            _ => 0,
        };
        grade + self.long[at]
    }
}

/// Pack up to 64 scores a byte at a time so the inner shifts are constants.
fn positive(group: &[i32]) -> u64 {
    let mut mask = 0;
    let (blocks, tail) = group.as_chunks::<8>();
    for (i, block) in blocks.iter().enumerate() {
        let mut bits = 0u8;
        for (bit, &points) in block.iter().enumerate() {
            bits |= u8::from(points > 0) << bit;
        }
        mask |= u64::from(bits) << (8 * i);
    }
    for (bit, &points) in tail.iter().enumerate() {
        mask |= u64::from(points > 0) << (8 * blocks.len() + bit);
    }
    mask
}

/// How much a word tells: a lot if few products have it.
fn rarity(all: usize, having: usize) -> i32 {
    let share = (all as f64 + 1.0) / (having.max(1) as f64 + 1.0);
    ((share.ln() * 100.0) as i32).max(20)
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
    fn new(word: Word, short_names: &[(Piece, String)]) -> Self {
        let same = |short: &Piece| match (&word, short) {
            (Word::English(word), Piece::English(short)) => word == short,
            (Word::Burmese(word), Piece::Burmese(short)) => word.letters == *short,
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
        let own = (0..=u8::MAX).zip(places.iter());
        let own = own.filter(|(_, places)| **places != 0);
        Self {
            long: letters.len().min(LONGEST),
            own: own.map(|(own, at)| (has_letter(own), *at)).collect(),
            places,
            volume: (1..)
                .zip(volumes)
                .find(|(_, names)| is(*names))
                .map(|(number, _)| number),
            letters,
        }
    }
}

impl Burmese {
    /// Whether so many of its letters are nowhere in the name that `near` gives nothing.
    fn is_unlike(&self, name: u64) -> bool {
        let missing = self.own.iter().filter(|(letter, _)| name & letter == 0);
        let missing: u32 = missing.map(|(_, places)| places.count_ones()).sum();
        self.fits(missing as usize) < WORST_FIT
    }

    /// Out of `FULL`, for a place in the name with so many wrong letters.
    fn fits(&self, wrong: usize) -> i32 {
        FULL * small(self.long - wrong) / small(self.long.max(1))
    }
}

/// One bit for a Burmese letter. A few share one.
fn has_letter(letter: u8) -> u64 {
    1 << (letter % 64)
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

/// Whether `alike` gives nothing, as far as the letters of both tell. Each word has some that the
/// other lacks, so neither is a part of the other, and there are too many of them.
fn is_unlike(word: &str, typed: u32, has: u32) -> bool {
    // `alike` can leave out an s at the end.
    let s = letters_in("s");
    let (more, less) = (typed & !has, has & !typed);
    let wrong = more.count_ones().max(less.count_ones()) as usize;
    more & !s != 0 && less & !s != 0 && wrong > most_wrong(word)
}

/// More wrong letters than this earn nothing.
fn most_wrong(word: &str) -> usize {
    word.len() * 3 / 7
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
    if word.len().abs_diff(own.len()) > most_wrong(word) {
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

/// Finds how well a word fits its best place in one name after another. Names in order often
/// begin alike, so each one goes on from where it differs from the last.
struct Fitting<'a> {
    word: &'a Burmese,
    /// After no letter of the name, after the first one, and so on.
    steps: Vec<Step>,
}

/// Myers' way: the bits of `up` and `down` say how each row of the usual table differs from the
/// one above, so a letter takes one step.
#[derive(Clone, Copy)]
struct Step {
    up: u64,
    down: u64,
    wrong: usize,
    least: usize,
}

impl<'a> Fitting<'a> {
    fn new(word: &'a Burmese) -> Self {
        let first = Step {
            up: !0,
            down: 0,
            wrong: word.long,
            least: word.long,
        };
        Self {
            word,
            steps: vec![first],
        }
    }

    /// `same` is how many letters the name has in common with the last one, or more if there was
    /// none.
    fn near(&mut self, name: &[u8], same: usize) -> i32 {
        let word = self.word;
        if word.long == 0 {
            return 0;
        }
        let last = 1_u64 << (word.long - 1);
        self.steps.truncate(same.saturating_add(1));
        let known = self.steps.len() - 1;
        let mut step = self.steps[known];
        for letter in &name[known..] {
            let same = word.places[usize::from(*letter)] | step.down;
            let across = ((same & step.up).wrapping_add(step.up) ^ step.up) | same;
            let more = step.down | !(across | step.up);
            let less = step.up & across;
            step.wrong += usize::from(more & last != 0);
            step.wrong -= usize::from(less & last != 0);
            step.least = step.least.min(step.wrong);
            step.up = (less << 1) | !(same | (more << 1));
            step.down = (more << 1) & same;
            self.steps.push(step);
        }
        let fits = word.fits(step.least);
        if fits < WORST_FIT {
            0
        } else {
            fits * fits / FULL
        }
    }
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

    fn shelf(goods: &[(&str, &str, &str)]) -> Shelf {
        let texts: Vec<String> = (goods.iter())
            .map(|(code, name, brand)| crate::text::search_text([*name, code, brand]))
            .collect();
        let goods = goods.iter().zip(&texts);
        Shelf::new(goods.map(|((code, name, brand), text)| Goods {
            code,
            name,
            brand,
            text,
        }))
    }

    fn codes(typed: &str, short_names: &[(&str, &str)]) -> Vec<&'static str> {
        let own = |text: &str| text.to_owned();
        let short_names: Vec<(String, String)> = (short_names.iter())
            .map(|(short, means)| (own(short), own(means)))
            .collect();
        let shelf = shelf(&GOODS);
        (shelf.find(
            typed,
            &short_names,
            30,
            |_| true,
            |one, other| one.cmp(&other),
        ))
        .into_iter()
        .map(|(at, _)| GOODS[at].0)
        .collect()
    }

    #[test]
    fn a_word_on_every_product_counts_the_same_as_on_every_visible_product() {
        let common = shelf(&GOODS[..4]);
        let mixed = shelf(&GOODS);
        let short = [("river".to_owned(), "math".to_owned())];
        let shown = |at| at < 4;
        let order = |one: usize, other| one.cmp(&other);
        for typed in [
            "river",
            "6 river",
            "river bend science",
            "river 21",
            "river ဘော",
        ] {
            let expected = mixed.find(typed, &short, 30, shown, order);
            assert_eq!(
                common.find(typed, &short, 30, shown, order),
                expected,
                "{typed}"
            );
        }
    }

    #[test]
    fn each_order_line_starts_with_clean_scores() {
        let mut scores = Scores::default();
        let short = [("rb".to_owned(), "river bend".to_owned())];
        for size in [GOODS.len(), 4, GOODS.len()] {
            let shelf = shelf(&GOODS[..size]);
            for (line, text) in [
                "6 rb math",
                "အပြာ",
                "80",
                "rb",
                "၅",
                "?",
                "ငါး",
                "5 science",
            ]
            .into_iter()
            .enumerate()
            {
                let shown = |at| at != line;
                let order = |a: usize, b| a.cmp(&b);
                let expected = shelf.find(text, &short, 10, shown, order);
                assert_eq!(
                    shelf.find_with(text, &short, 10, shown, order, &mut scores),
                    expected,
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn numbered_lines_keep_exact_scores_codes_and_ties_across_groups() {
        // Matches just before and after group boundaries, including a hidden
        // product. A number can also be part of another number or a code.
        let mut goods = [("RB999", "6 River Math 999", ""); 131];
        for at in [0, 63, 64, 128] {
            goods[at].1 = "6 River Math 13";
        }
        for at in [65, 127] {
            goods[at] = ("RB13", "6 River Math 14", "");
        }
        goods[130] = ("RB130", "6 River Math 130", "");
        let shelf = shelf(&goods);
        let short = [
            ("rm".to_owned(), "River Math".to_owned()),
            ("ＲＭ".to_owned(), "science".to_owned()),
        ];
        let mut scores = shelf.order(&short, |at| at != 64);
        let reverse = |a: usize, b: usize| b.cmp(&a);
        let mut line = |typed| shelf.in_order(typed, 10, reverse, &mut scores);
        let thirteen = [
            (128, 944),
            (63, 944),
            (0, 944),
            (130, 550),
            (127, 550),
            (65, 550),
        ];
        assert_eq!(line("river math 13"), thirteen);
        assert_eq!(line("river math 14"), [(127, 944), (65, 944)]);
        assert_eq!(line("river math 130"), [(130, 944)]);
        assert!(line("river math 12").is_empty());
        assert_eq!(line("13"), thirteen);
        assert_eq!(line("13 14"), [(127, 550), (65, 550)]);
        assert_eq!(line("RM ၁၄"), [(127, 944), (65, 944)]);
        assert_eq!(line("rm 13"), thirteen);
        assert_eq!(
            line("rb13"),
            [
                (130, 1550),
                (127, 1550),
                (65, 1550),
                (128, 944),
                (63, 944),
                (0, 944),
            ]
        );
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
            let word = Burmese::new(word.to_vec());
            assert_eq!(Fitting::new(&word).near(&name, 0), points);
        }
    }

    #[test]
    fn a_short_list_has_the_same_scores_and_ties_as_the_full_list() {
        let goods = GOODS.repeat(16);
        let shelf = shelf(&goods);
        let shown = |at: usize| !at.is_multiple_of(7);
        let order = |a: usize, b: usize| b.cmp(&a);
        let short = [("rb".to_owned(), "River Bend".to_owned())];
        for typed in ["river", "rb 6", "math", "5", "rb000", "p", "ဘောပင်", "ပုံပြင်"]
        {
            let all = shelf.find(typed, &short, goods.len(), shown, order);
            for most in [0, 1, 2, 5, 10, 30] {
                let found = shelf.find(typed, &short, most, shown, order);
                assert_eq!(found, all[..most.min(all.len())], "{typed}, {most}");
            }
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
                let shelf = shelf(&[(one, other, one)]);
                shelf.find(one, &[], 1, |_| true, |_, _| Ordering::Equal);
                shelf.find(other, &[], 0, |_| true, |_, _| Ordering::Equal);
            }
        }
    }
}
