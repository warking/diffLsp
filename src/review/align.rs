//! Refine a single Git replacement into ordered pairs and one-sided runs.
use super::{Document, Range};

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Pair,
    Remove,
    Add,
}

// Sorted adjacent characters retain fragments of renamed identifiers. Ignore
// spacing and punctuation-only pairs so indentation and braces don't steer a match.
fn fragments(line: &str) -> Vec<(char, char)> {
    let mut chars = line.chars().filter(|c| !c.is_whitespace());
    let Some(mut prev) = chars.next() else {
        return Vec::new();
    };
    let mut pairs = Vec::with_capacity(line.len().saturating_sub(1));
    for c in chars {
        if prev.is_alphanumeric() || c.is_alphanumeric() {
            pairs.push((prev, c));
        }
        prev = c;
    }
    pairs.sort_unstable();
    pairs
}

struct Signature<'a> {
    line: &'a str,
    pairs: Vec<(char, char)>,
}

impl<'a> Signature<'a> {
    fn new(line: &'a str) -> Self {
        Self {
            line,
            pairs: fragments(line),
        }
    }

    fn identifiers(&self) -> impl Iterator<Item = &str> {
        self.line
            .split(|c| !crate::text::is_ident(c))
            .filter(|s| !s.is_empty())
    }
}

fn score(left: &Signature<'_>, right: &Signature<'_>) -> usize {
    // A shared call or assignment target can be the only stable part of a
    // line when a long argument or value is replaced.
    let prefix = left
        .identifiers()
        .zip(right.identifiers())
        .take_while(|(x, y)| x == y)
        .map(|(word, _)| word.chars().count())
        .sum::<usize>();
    let (mut a, mut b) = (left.pairs.as_slice(), right.pairs.as_slice());
    let total = a.len() + b.len();
    let mut shared = 0;
    while let (Some(x), Some(y)) = (a.first(), b.first()) {
        if x == y {
            shared += 1;
        }
        if x <= y {
            a = &a[1..];
        }
        if y <= x {
            b = &b[1..];
        }
    }
    // Keep weak matches positional. Reward matching names and substantial
    // fragment overlap (Dice coefficient above 45%).
    let similarity = if shared >= 2 { 200 * shared / total } else { 0 };
    10 + 2 * prefix.min(12) + similarity.saturating_sub(45)
}

#[derive(Default)]
pub(super) struct Matcher {
    steps: Vec<Step>,
    scores: Vec<usize>,
    work: usize,
}

impl Matcher {
    fn prepare(&mut self, docs: &[Document; 2], lines: &[Range<usize>; 2]) {
        self.steps.clear();
        let [n, m] = lines.each_ref().map(|r| r.len());
        if n == 0 || m == 0 || (n == 1 && m == 1) || n.saturating_mul(m) > 16_384 {
            return;
        }
        // Bound both the table and the work of intersecting every candidate's
        // fragments. Large generated edits keep linear, positional pairing.
        let [a, b] = [0, 1].map(|s| {
            lines[s]
                .clone()
                .map(|i| docs[s].line(i).len())
                .sum::<usize>()
        });
        if a + b > 65_536 {
            return;
        }
        let work = n * m + a * m + b * n;
        if work > 1_000_000 || self.work + work > 4_000_000 {
            return;
        }
        self.work += work;
        let added: Vec<_> = lines[1]
            .clone()
            .map(|j| Signature::new(docs[1].line(j)))
            .collect();
        self.steps.resize(n * m, Step::Pair);
        self.scores.clear();
        self.scores.resize(m + 1, 0);
        // Best total score for each pair of suffixes. Only the traceback needs
        // the whole grid. Prefer the earliest pair when several paths tie.
        for i in (0..n).rev() {
            let removed = Signature::new(docs[0].line(lines[0].start + i));
            let mut diagonal = 0;
            for j in (0..m).rev() {
                let pair = diagonal + score(&removed, &added[j]);
                let remove = self.scores[j];
                let add = self.scores[j + 1];
                diagonal = remove;
                let best = pair.max(remove).max(add);
                self.scores[j] = best;
                self.steps[i * m + j] = if best == pair {
                    Step::Pair
                } else if best == remove {
                    Step::Remove
                } else {
                    Step::Add
                };
            }
        }
    }

    pub(super) fn runs(
        &mut self,
        docs: &[Document; 2],
        lines: [Range<usize>; 2],
    ) -> impl Iterator<Item = [Range<usize>; 2]> + '_ {
        self.prepare(docs, &lines);
        let [old, new] = lines;
        let (mut i, mut j) = (old.start, new.start);
        std::iter::from_fn(move || {
            let (a, b) = (i, j);
            if i == old.end {
                j = new.end;
            } else if j == new.end {
                i = old.end;
            } else if self.steps.is_empty() {
                let count = (old.end - i).min(new.end - j);
                i += count;
                j += count;
            } else {
                let step = |i, j| self.steps[(i - old.start) * new.len() + j - new.start];
                let kind = step(i, j);
                while i < old.end && j < new.end && step(i, j) == kind {
                    i += usize::from(kind != Step::Add);
                    j += usize::from(kind != Step::Remove);
                }
            }
            (a != i || b != j).then_some([a..i, b..j])
        })
    }
}
