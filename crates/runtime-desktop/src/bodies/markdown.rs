#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Marks {
   pub bold: bool,
   pub code: bool,
   pub link: bool,
}

pub enum Piece {
   Word(String, Marks),
   Break,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pair {
   Bold,
   Underline,
   Strike,
   Spoiler,
   Italic,
   ItalicUnderscore,
}

impl Pair {
   const ALL: [Self; 6] = [
      Self::Bold,
      Self::Underline,
      Self::Strike,
      Self::Spoiler,
      Self::Italic,
      Self::ItalicUnderscore,
   ];

   const fn marker(self) -> &'static str {
      match self {
         Self::Bold => "**",
         Self::Underline => "__",
         Self::Strike => "~~",
         Self::Spoiler => "||",
         Self::Italic => "*",
         Self::ItalicUnderscore => "_",
      }
   }

   const fn only_between_words(self) -> bool {
      matches!(self, Self::ItalicUnderscore)
   }
}

struct Span<'a> {
   len:   usize,
   text:  &'a str,
   marks: Marks,
}

const MAX_PIECES: usize = 400;
const ESCAPABLE: &str = "\\*_~|`[]()<>#-";
const LINK_SCHEMES: [&str; 2] = ["https://", "http://"];

pub fn pieces(text: &str) -> Vec<Piece> {
   let mut pieces = Vec::new();
   for (run, marks) in runs(text) {
      let words = if marks.code {
         vec![run.as_str()]
      } else {
         run.split_inclusive(['\n', ' ']).collect()
      };
      for word in words {
         if pieces.len() >= MAX_PIECES {
            pieces.push(Piece::Word("…".to_owned(), Marks::default()));
            return pieces;
         }
         match word.strip_suffix('\n') {
            Some(word) => {
               if !word.is_empty() {
                  pieces.push(Piece::Word(word.to_owned(), marks));
               }
               pieces.push(Piece::Break);
            },
            None => pieces.push(Piece::Word(word.to_owned(), marks)),
         }
      }
   }
   pieces
}

fn runs(text: &str) -> Vec<(String, Marks)> {
   let mut runs = Vec::new();
   let mut open = Vec::<Pair>::new();
   let mut rest = text;
   let mut prev = None;
   while let Some(c) = rest.chars().next() {
      let plain = Marks {
         bold: open.contains(&Pair::Bold),
         ..Marks::default()
      };
      if let Some(escaped) = rest
         .strip_prefix('\\')
         .and_then(|after| after.chars().next())
         .filter(|next| ESCAPABLE.contains(*next))
      {
         append(&mut runs, &escaped.to_string(), plain);
         rest = &rest[1 + escaped.len_utf8()..];
         prev = Some(escaped);
         continue;
      }
      if let Some(span) = code_span(rest).or_else(|| link_span(rest, plain)) {
         append(&mut runs, span.text, span.marks);
         rest = &rest[span.len..];
         prev = span.text.chars().next_back();
         continue;
      }
      if let Some(pair) = marker_toggled_at(rest, prev, &open) {
         if let Some(at) = open.iter().position(|&opened| opened == pair) {
            open.remove(at);
         } else {
            open.push(pair);
         }
         rest = &rest[pair.marker().len()..];
         continue;
      }
      append(&mut runs, &rest[..c.len_utf8()], plain);
      rest = &rest[c.len_utf8()..];
      prev = Some(c);
   }
   runs
}

fn append(runs: &mut Vec<(String, Marks)>, text: &str, marks: Marks) {
   match runs.last_mut() {
      Some((last, last_marks)) if *last_marks == marks => last.push_str(text),
      _ => runs.push((text.to_owned(), marks)),
   }
}

fn code_span(rest: &str) -> Option<Span<'_>> {
   let fence = if rest.starts_with("```") { "```" } else { "`" };
   let after = rest.strip_prefix(fence)?;
   let end = after.find(fence).filter(|&end| end > 0)?;
   Some(Span {
      len:   fence.len() * 2 + end,
      text:  after[..end].trim_matches('\n'),
      marks: Marks {
         code: true,
         ..Marks::default()
      },
   })
}

fn link_span(rest: &str, plain: Marks) -> Option<Span<'_>> {
   let marks = Marks { link: true, ..plain };
   let is_url = |text: &str| LINK_SCHEMES.iter().any(|scheme| text.starts_with(scheme));
   if let Some(after) = rest.strip_prefix('[') {
      let label_end = after.find("](").filter(|&end| !after[..end].contains('\n'))?;
      let url = &after[label_end + 2..];
      let url_end = url.find(')')?;
      return (is_url(url) && !url[..url_end].contains(char::is_whitespace)).then(|| {
         Span {
            len: 1 + label_end + 2 + url_end + 1,
            text: &after[..label_end],
            marks,
         }
      });
   }
   if !is_url(rest) {
      return None;
   }
   let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
   Some(Span {
      len,
      text: &rest[..len],
      marks,
   })
}

fn marker_toggled_at(rest: &str, prev: Option<char>, open: &[Pair]) -> Option<Pair> {
   let in_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
   let pair = Pair::ALL
      .into_iter()
      .filter(|pair| rest.starts_with(pair.marker()))
      .max_by_key(|pair| pair.marker().len())?;
   let after = &rest[pair.marker().len()..];
   let next = after.chars().next();
   let can_close = || !pair.only_between_words() || !in_word(next);
   let can_open = || {
      next.is_some_and(|next| !next.is_whitespace())
         && after.contains(pair.marker())
         && (!pair.only_between_words() || !in_word(prev))
   };
   let toggles = if open.contains(&pair) { can_close() } else { can_open() };
   toggles.then_some(pair)
}
