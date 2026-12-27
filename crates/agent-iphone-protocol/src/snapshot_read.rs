// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 sachdevaethan5-prog
//
// Not part of agent-iphone 0.4.31. Added on 2026-12-24.

//! Reading the screen with a snapshot: one answer with everything the app in front has, all of it
//! from the same moment.
//!
//! The phone makes a whole dump from two things: which app is in front, and the list that app gives
//! of what can be read on it. This asks for the same two, so it can't leave out what a whole dump
//! would show. Only the words and positions come from the snapshot, instead of one question each.
//! What isn't as it was in the last whole dump ends in a new one:
//!
//! - Another app is in front once everything is read, or none, like on a locked phone.
//! - It's the home screen, which is also the lock screen, Control Center and the notifications.
//! - Something in the list isn't in the snapshot, like a sheet that belongs to another app.
//! - The keyboard is up, or the screen was turned.
//! - The list isn't the same before and after the snapshot, a few times in a row.

use std::collections::{HashMap, HashSet};

use crate::ax_archive::KaValue;
use crate::ax_tree::{
    ATTR_CHILDREN, ATTR_FRAME, ATTR_LABEL, ATTR_ROLE, ATTR_TRAITS, ATTR_VALUE,
    ATTR_VISIBLE_CHILDREN, Dump, DumpKind, HEADER_TRAIT, IMAGE_TRAIT, ObjKey, PLAYS_SOUND_TRAIT,
    RawElement, STATIC_TEXT_TRAIT, SUMMARY_TRAIT, children_of, frame_of,
};
use crate::quick_read::{
    ANOTHER_APP, Answers, FRONT, HIDDEN, KEYBOARD, MOST_ELEMENTS, Question, Rounds, TOO_MUCH,
    TURNED, Why, is_front, is_typing, keep, reached, text, traits,
};

/// Attributes of an app by their numbers in Apple's AccessibilityPlatformTranslation.
pub(crate) const BUNDLE_ID: i64 = 6;
pub(crate) const SNAPSHOT: i64 = 52;

/// What a snapshot is asked for, by the numbers of UIAccessibility, and what that is in a dump.
const PARTS: [(i64, i64); 4] = [
    (2001, ATTR_LABEL),
    (2003, ATTR_FRAME),
    (2004, ATTR_TRAITS),
    (2006, ATTR_VALUE),
];
/// The kind of an element, by the numbers of XCUIElement.ElementType. These scroll.
const N_KIND: i64 = 5058;
const TABLE: i64 = 26;
const COLLECTION: i64 = 32;
const SCROLL_VIEW: i64 = 46;

/// Its home screen is in front as an app of its own.
const HOME: &str = "com.apple.springboard";

pub(crate) const HOME_SCREEN: Why = "the home or lock screen";
pub(crate) const NO_SNAPSHOT: Why = "no snapshot came";
pub(crate) const NOT_IN_IT: Why = "something isn't in the snapshot";
const OTHERS: Why = "something of another app is on it";
const MOVING: Why = "the list went on changing";

/// So often a list that changes meanwhile is read again.
const TRIES: usize = 4;

/// With only these traits, an element's value is what the snapshot says, and nothing asks its role.
const PLAIN: u64 =
    STATIC_TEXT_TRAIT | HEADER_TRAIT | IMAGE_TRAIT | SUMMARY_TRAIT | PLAYS_SOUND_TRAIT;
/// Roles whose value is something else: tabs and the like, and the two kinds of text field.
const OTHER_VALUE: [i64; 3] = [9, 13, 18];

pub(crate) struct SnapshotRead<'a> {
    last: &'a Dump,
    app: ObjKey,
    asking: Vec<Question>,
    now: Dump,
    snapshot: Snapshot,
    tries: usize,
    /// Whether it was already asked that this app isn't the home screen.
    known: bool,
    /// See [`HIDDEN`].
    leaves_out: bool,
    hidden: Vec<ObjKey>,
}

impl<'a> SnapshotRead<'a> {
    pub(crate) fn after(last: &'a Dump, leaves_out: bool, known: bool) -> Result<Self, Why> {
        let &[app] = &last.applications[..] else {
            return Err("not one app");
        };
        let reached = reached(last);
        for k in last.elements.keys() {
            if k.pid != app.pid {
                return Err(OTHERS);
            }
            if !reached.contains(k) {
                return Err("something on it isn't in the app's list");
            }
        }
        let mut reading = Self {
            last,
            app,
            asking: Vec::new(),
            now: Dump::new(DumpKind::Initial, last.dump_type.clone()),
            snapshot: Snapshot::default(),
            tries: 0,
            known,
            leaves_out,
            hidden: Vec::new(),
        };
        reading.start();
        Ok(reading)
    }

    /// The list that most of the texts are in.
    pub(crate) fn list(&self) -> Option<List> {
        let mut lists: HashMap<ObjKey, (HashSet<ObjKey>, usize)> = HashMap::new();
        for (k, _) in (self.now.elements.iter()).filter(|(_, e)| text(e).is_some()) {
            let mut at = *k;
            while let Some((list, level)) = self.snapshot.inside.get(&at) {
                let found = lists.entry(*list).or_insert((HashSet::new(), *level));
                found.0.insert(*k);
                at = *list;
            }
        }
        // The innermost, if there's one around another.
        let most = lists
            .into_iter()
            .max_by_key(|(k, (texts, level))| (texts.len(), *level, *k));
        most.map(|(key, (texts, _))| List { key, texts })
    }

    fn start(&mut self) {
        self.now = Dump::new(DumpKind::Initial, self.last.dump_type.clone());
        self.now.applications.push(self.app);
        self.hidden.clear();
        self.asking = vec![(self.app, ATTR_VISIBLE_CHILDREN), (self.app, SNAPSHOT)];
        if !self.known {
            self.asking.push((self.app, BUNDLE_ID));
        }
    }

    /// It has changed while it was read, so all of it again.
    fn again(&mut self, why: Why) -> Result<bool, Why> {
        self.tries += 1;
        if self.tries >= TRIES {
            return Err(why);
        }
        self.start();
        Ok(false)
    }

    /// The first answers: the app's list, and the snapshot after it.
    fn begin(&mut self, mut got: Answers, snapshot: KaValue) -> Result<bool, Why> {
        if !self.known {
            match got.remove(&(self.app, BUNDLE_ID)).as_ref() {
                Some(KaValue::String(id)) if id == HOME => return Err(HOME_SCREEN),
                Some(KaValue::String(_)) => self.known = true,
                _ => return Err("it doesn't say which app it is"),
            }
        }
        self.snapshot = Snapshot::from(&snapshot).ok_or(NO_SNAPSHOT)?;
        let list = got.remove(&(self.app, ATTR_VISIBLE_CHILDREN));
        let old = &self.last.elements[&self.app];
        let here = self.snapshot.parts.get(&self.app).ok_or(NOT_IN_IT)?;
        if frame_of(here) != frame_of(old) {
            return Err(TURNED);
        }
        let app = self.now.touch(self.app);
        app.is_application = true;
        app.attrs
            .insert(ATTR_VISIBLE_CHILDREN, list.ok_or("an answer is missing")?);
        keep(app, old);
        self.open(self.app)
    }

    /// Take up what's in `k`, and see whether that's all.
    fn open(&mut self, k: ObjKey) -> Result<bool, Why> {
        for child in children_of(&self.now.elements[&k], false) {
            if !self.now.elements.contains_key(&child) && !self.add(child)? {
                return self.again(NOT_IN_IT);
            }
        }
        if self.now.elements.len() > MOST_ELEMENTS {
            return Err(TOO_MUCH);
        }
        Ok(true)
    }

    /// `false` if the snapshot doesn't have it.
    fn add(&mut self, k: ObjKey) -> Result<bool, Why> {
        if k.pid != self.app.pid {
            return Err(OTHERS);
        }
        let Some(part) = self.snapshot.parts.get(&k) else {
            return Ok(false);
        };
        let mut el = part.clone();
        if is_typing(&el) {
            return Err(KEYBOARD);
        }
        let known = self.last.elements.get(&k).filter(|old| {
            text(old).is_some()
                && text(old) == text(&el)
                && traits(old) == traits(&el)
                && children_of(old, false).is_empty()
        });
        if let Some(old) = known {
            keep(&mut el, old);
            let role = el.attrs.get(&ATTR_ROLE).and_then(KaValue::as_i64);
            if role.is_none_or(|r| OTHER_VALUE.contains(&r)) {
                self.asking.push((k, ATTR_VALUE));
            }
        } else {
            self.asking.push((k, ATTR_VISIBLE_CHILDREN));
            if traits(&el) & !PLAIN != 0 {
                self.asking.extend([(k, ATTR_ROLE), (k, ATTR_VALUE)]);
            }
            if text(&el).is_none() && !self.leaves_out {
                self.asking.push((k, ATTR_CHILDREN));
            }
        }
        *self.now.touch(k) = el;
        Ok(true)
    }

    /// The answers after the snapshot: what it doesn't have, and whether it's all still there.
    fn go_on(&mut self, asked: &[Question], mut got: Answers) -> Result<bool, Why> {
        let mut answer = |q: &Question| got.remove(q).ok_or("an answer is missing");
        if !is_front(self.app, &answer(&(self.app, FRONT))?) {
            return Err(ANOTHER_APP);
        }
        let mut list = RawElement::default();
        list.attrs.insert(
            ATTR_VISIBLE_CHILDREN,
            answer(&(self.app, ATTR_VISIBLE_CHILDREN))?,
        );
        if children_of(&list, false) != children_of(&self.now.elements[&self.app], false) {
            return self.again(MOVING);
        }
        let app = self.app;
        let others = || asked.iter().filter(|q| q.0 != app);
        for q in others() {
            let answer = answer(q)?;
            self.now.touch(q.0).attrs.insert(q.1, answer);
        }
        let opened: Vec<ObjKey> = others()
            .filter(|q| q.1 == ATTR_VISIBLE_CHILDREN)
            .map(|q| q.0)
            .collect();
        for k in opened {
            let el = self.now.touch(k);
            // What an element has without calling it visible, a whole dump may leave out.
            let all = el.attrs.remove(&ATTR_CHILDREN);
            if children_of(el, false).is_empty()
                && let Some(all) = all
            {
                let mut el = RawElement::default();
                el.attrs.insert(ATTR_CHILDREN, all);
                self.hidden.extend(children_of(&el, false));
            }
            let tries = self.tries;
            self.open(k)?;
            if self.tries > tries {
                return Ok(false);
            }
        }
        match self.hidden.is_empty() {
            true => Ok(self.asking.is_empty()),
            false => Err(HIDDEN),
        }
    }
}

impl Rounds for SnapshotRead<'_> {
    fn questions(&self) -> &[Question] {
        &self.asking
    }

    fn answered(&mut self, mut got: Answers) -> Result<bool, Why> {
        let asked = std::mem::take(&mut self.asking);
        let done = match got.remove(&(self.app, SNAPSHOT)) {
            // The end is always a round after the snapshot, which shows that it still holds.
            Some(snapshot) => self.begin(got, snapshot).map(|_| false),
            None => self.go_on(&asked, got),
        }?;
        if !done && !self.asking.contains(&(self.app, SNAPSHOT)) {
            self.asking
                .extend([(self.app, ATTR_VISIBLE_CHILDREN), (self.app, FRONT)]);
        }
        Ok(done)
    }

    fn into_dump(self) -> Dump {
        self.now
    }

    fn hidden(self) -> Vec<ObjKey> {
        self.hidden
    }
}

#[derive(Default)]
struct Snapshot {
    /// Everything in it, with what a dump would have about it.
    parts: HashMap<ObjKey, RawElement>,
    /// The next list each of them is in, and how deep that one is.
    inside: HashMap<ObjKey, (ObjKey, usize)>,
}

impl Snapshot {
    fn from(answer: &KaValue) -> Option<Self> {
        let mut all = Self::default();
        let mut open = vec![(answer, None, 0)];
        while let Some((at, list, level)) = open.pop() {
            let Some(k) = at
                .get("UIAccessibilitySnapshotKeyElement")
                .and_then(ObjKey::from_ka)
            else {
                continue;
            };
            let said = at.get("UIAccessibilitySnapshotKeyAttributes");
            let value = |number: i64| match said {
                Some(KaValue::Dict(all)) => {
                    let mut all = all.iter();
                    let found = all.find(|(k, _)| k.as_i64() == Some(number));
                    found.map_or(KaValue::Null, |(_, v)| v.clone())
                }
                _ => KaValue::Null,
            };
            let mut part = RawElement::default();
            part.attrs
                .extend(PARTS.map(|(number, attribute)| (attribute, value(number))));
            all.parts.insert(k, part);
            if let Some(list) = list {
                all.inside.insert(k, list);
            }
            let scrolls = matches!(
                value(N_KIND).as_i64(),
                Some(TABLE | COLLECTION | SCROLL_VIEW)
            );
            let list = if scrolls { Some((k, level)) } else { list };
            let children = at.get("UIAccessibilitySnapshotKeyChildren");
            let children = children.and_then(KaValue::as_array).unwrap_or_default();
            open.extend(children.iter().map(|c| (c, list, level + 1)));
        }
        (!all.parts.is_empty()).then_some(all)
    }
}

/// What to ask a snapshot with, see [`crate::ax_tree::attribute_request_as`].
pub(crate) fn parameter() -> plist::Value {
    let numbers = PARTS.iter().map(|p| p.0).chain([N_KIND]);
    let fields = [
        (
            "attributes",
            plist::Value::Array(numbers.map(Into::into).collect()),
        ),
        ("maxDepth", 56.into()),
        ("maxChildren", 60.into()),
        ("maxArrayCount", i64::from(i32::MAX).into()),
        ("traverseFromParentsToChildren", true.into()),
        ("snapshotKeyHonorModalViews", false.into()),
    ];
    let fields = fields.into_iter().map(|(k, v)| (k.to_string(), v));
    plist::Value::Dictionary(fields.collect())
}

/// A list on the screen, and the elements with a text that are in it.
#[derive(Debug)]
pub(crate) struct List {
    pub(crate) key: ObjKey,
    texts: HashSet<ObjKey>,
}

/// How far the texts of `list` went down since `before`. `None` if none of them is still there.
pub(crate) fn moved(before: &Dump, list: &List, now: &Dump) -> Option<f64> {
    let place = |e: &RawElement| Some((text(e)?, frame_of(e)?.y));
    // The same text can be there twice, and an element can get another one.
    let once = |on: &Dump| {
        let mut heights: HashMap<String, Option<f64>> = HashMap::new();
        for (words, y) in on.elements.values().filter_map(place) {
            heights
                .entry(words)
                .and_modify(|y| *y = None)
                .or_insert(Some(y));
        }
        heights
    };
    let (once_before, once_now) = (once(before), once(now));
    let mut far: Vec<f64> = (list.texts.iter())
        .filter_map(|k| {
            let (words, y) = place(before.elements.get(k)?)?;
            let same = now.elements.get(k).and_then(place);
            match same.filter(|now| now.0 == words) {
                Some(now) => Some(now.1 - y),
                None => Some((*once_now.get(&words)?)? - (*once_before.get(&words)?)?),
            }
        })
        .collect();
    let found = far.len();
    far.retain(|d| *d != 0.0);
    if far.is_empty() {
        // One that stays at the top of a list says nothing about the rest, if that's gone.
        return (found * 2 >= list.texts.len()).then_some(0.0);
    }
    far.sort_by(f64::total_cmp);
    Some(far[far.len() / 2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax_tree::{BUTTON_TRAIT, KEYBOARD_KEY_TRAIT, TEXT_ENTRY_TRAIT, build_screen};
    use crate::quick_read::made_up::*;

    const OTHER: ObjKey = ObjKey {
        pid: 7,
        object_id: 1,
    };

    type Says = fn(Question) -> Option<KaValue>;

    /// A read of a phone that shows something else for each round of questions, and stays on the
    /// last. `says` is what it answers instead. Also what it was asked in each round.
    fn read_as(
        last: &Dump,
        screens: &[Dump],
        says: Says,
    ) -> Result<(Dump, Vec<Vec<Question>>), Why> {
        let mut reading = SnapshotRead::after(last, false, false)?;
        let mut asked = Vec::new();
        for round in 0.. {
            let on = &screens[round.min(screens.len() - 1)];
            let questions = reading.questions().to_vec();
            let answers = questions
                .iter()
                .map(|q| (*q, says(*q).unwrap_or_else(|| answer(on, *q))))
                .collect();
            asked.push(questions);
            if reading.answered(answers)? {
                break;
            }
        }
        Ok((reading.into_dump(), asked))
    }

    fn read(last: &Dump, on: &Dump) -> Result<(Dump, Vec<Vec<Question>>), Why> {
        read_as(last, std::slice::from_ref(on), |_| None)
    }

    fn why(last: &Dump, screens: &[Dump], says: Says) -> Why {
        read_as(last, screens, says).map(|_| ()).unwrap_err()
    }

    fn before() -> Dump {
        chat(&[
            (10, "First", 200.0),
            (11, "Second", 300.0),
            (12, "Third", 400.0),
        ])
    }

    fn set(on: &mut Dump, k: ObjKey, attribute: i64, v: KaValue) {
        on.touch(k).attrs.insert(attribute, v);
    }

    // What the home screen, a lock screen, a sheet or an alert has on it must never be missing
    // because the app behind it was read instead.

    #[test]
    fn a_snapshot_of_an_app_that_is_not_in_front_is_never_used() {
        // An alert of the phone's or another app, and a locked phone, which says none is in front.
        // The app behind that still answers everything as if nothing had happened.
        let fronts: [Says; 2] = [
            |q| (q.1 == FRONT).then(|| element(OTHER)),
            |q| (q.1 == FRONT).then_some(KaValue::Null),
        ];
        for front in fronts {
            assert_eq!(why(&before(), &[before()], front), ANOTHER_APP);
        }
        // It's asked after everything else.
        let (_, asked) = read(&before(), &before()).unwrap();
        assert_eq!(asked.last().unwrap().last(), Some(&(APP, FRONT)));
        assert!(!asked[0].contains(&(APP, FRONT)));
    }

    #[test]
    fn the_home_screen_is_left_to_a_whole_dump() {
        // Also the lock screen, Control Center and the notifications.
        let home: Says = |q| (q.1 == BUNDLE_ID).then(|| KaValue::String(HOME.into()));
        assert_eq!(why(&before(), &[before()], home), HOME_SCREEN);
        // And one that doesn't say what it is.
        let silent: Says = |q| (q.1 == BUNDLE_ID).then_some(KaValue::Null);
        assert!(read_as(&before(), &[before()], silent).is_err());
    }

    #[test]
    fn a_sheet_of_another_app_ends_in_a_whole_dump() {
        // It's in this app's list, and nothing in the snapshot tells of it.
        let mut sheet = before();
        add(&mut sheet, APP, OTHER, Some("Approve"), 700.0);
        assert_eq!(
            why(&before(), std::slice::from_ref(&sheet), |_| None),
            OTHERS
        );
        // While it's there, nothing more is asked.
        assert_eq!(why(&sheet, &[before()], |_| panic!("asked")), OTHERS);
        // Deeper in as well.
        let mut inside = before();
        add(&mut inside, APP, key(20), None, 700.0);
        add(&mut inside, key(20), OTHER, Some("Approve"), 710.0);
        assert_eq!(why(&before(), &[inside], |_| None), OTHERS);
    }

    #[test]
    fn whatever_the_list_has_and_the_snapshot_does_not_ends_in_a_whole_dump() {
        // The snapshot is from before a sheet came up, every time.
        let mut sheet = before();
        add(&mut sheet, APP, key(20), Some("Approve"), 700.0);
        let mut reading = SnapshotRead::after(&sheet, false, false).unwrap();
        let mut rounds = 0;
        let end = loop {
            let old = |q: &Question| match q.1 {
                SNAPSHOT => answer(&before(), *q),
                _ => answer(&sheet, *q),
            };
            let answers = reading.questions().iter().map(|q| (*q, old(q))).collect();
            rounds += 1;
            match reading.answered(answers) {
                Ok(done) => assert!(!done),
                Err(why) => break why,
            }
        };
        assert_eq!((end, rounds), (NOT_IN_IT, TRIES));
        // What a whole dump has outside the app's list can't be found by asking for that.
        let mut loose = before();
        loose.touch(key(30));
        assert!(read(&loose, &before()).is_err());
        // Nor can two apps next to each other be told apart.
        let mut two = before();
        two.applications.push(OTHER);
        assert!(read(&two, &before()).is_err());
    }

    #[test]
    fn a_snapshot_gives_the_same_as_a_whole_dump() {
        let mut after = chat(&[
            (13, "Zeroth", 200.0),
            (10, "First", 500.0),
            (11, "Second", 600.0),
            (12, "Load more", 700.0),
        ]);
        set(
            &mut after,
            key(12),
            ATTR_TRAITS,
            KaValue::UInt(BUTTON_TRAIT),
        );
        set(&mut after, key(12), ATTR_ROLE, KaValue::Int(2));
        // Without a text, with something in it, and a text with one more in it.
        add(&mut after, APP, key(20), None, 100.0);
        add(&mut after, key(20), key(21), Some("Inside"), 110.0);
        add(&mut after, key(13), key(22), Some("1 Reply"), 220.0);
        let (now, asked) = read(&before(), &after).unwrap();
        assert_eq!(
            build_screen(&now, false, false),
            build_screen(&after, false, false)
        );
        // Of what was there before, nothing is asked one by one.
        let mut asked = asked.iter().flatten();
        assert!(!asked.any(|q| [key(10), key(11)].contains(&q.0)));
    }

    #[test]
    fn a_text_field_says_itself_what_is_in_it() {
        // A snapshot has its value, but a whole dump may have the grey words in it instead.
        let field = key(30);
        let on = |value: &str| {
            let mut on = before();
            add(&mut on, APP, field, Some("Message"), 880.0);
            set(&mut on, field, ATTR_TRAITS, KaValue::UInt(TEXT_ENTRY_TRAIT));
            set(&mut on, field, ATTR_ROLE, KaValue::Int(13));
            set(&mut on, field, ATTR_VALUE, KaValue::String(value.into()));
            on
        };
        let grey: Says =
            |q| (q == (key(30), ATTR_VALUE)).then(|| KaValue::String("Text Message".into()));
        for last in [before(), on("")] {
            let (now, _) = read_as(&last, &[on("")], grey).unwrap();
            let value = now.elements[&field].attrs[&ATTR_VALUE].as_str();
            assert_eq!(value, Some("Text Message"));
        }
    }

    #[test]
    fn a_list_that_changes_meanwhile_is_read_again() {
        let row = |y: f64| chat(&[(10, "First", y), (11, "Second", y + 100.0)]);
        let more = chat(&[
            (13, "Zeroth", 200.0),
            (10, "First", 300.0),
            (11, "Second", 400.0),
        ]);
        // It glides on, which changes nothing: all positions are from the same moment.
        let gliding = [row(300.0), row(320.0)];
        let (now, _) = read_as(&before(), &gliding, |_| None).unwrap();
        assert_eq!(
            build_screen(&now, false, false),
            build_screen(&row(300.0), false, false)
        );
        // A text comes in after the snapshot.
        let (now, _) = read_as(&before(), &[row(300.0), more.clone()], |_| None).unwrap();
        assert_eq!(
            build_screen(&now, false, false),
            build_screen(&more, false, false)
        );
        // One after the other goes on doing so.
        let all: Vec<Dump> = (0..20).map(|i| chat(&[(100 + i, "Row", 200.0)])).collect();
        assert_eq!(why(&before(), &all, |_| None), MOVING);
    }

    #[test]
    fn the_keyboard_and_a_turned_screen_are_left_to_a_whole_dump() {
        let mut typing = before();
        add(&mut typing, APP, key(31), Some("Q"), 650.0);
        let bits = KaValue::UInt(KEYBOARD_KEY_TRAIT);
        set(&mut typing, key(31), ATTR_TRAITS, bits);
        assert_eq!(why(&before(), &[typing], |_| None), KEYBOARD);

        let mut turned = before();
        set(&mut turned, APP, ATTR_FRAME, rect(0.0, 0.0, 956.0, 440.0));
        assert_eq!(why(&before(), &[turned], |_| None), TURNED);

        let rows: Vec<_> = (0..200).map(|i| (100 + i, "Row", i as f64)).collect();
        assert_eq!(why(&before(), &[chat(&rows)], |_| None), TOO_MUCH);

        // Something without a text that has more in it than it shows.
        let mut hidden = before();
        add(&mut hidden, APP, key(40), None, 300.0);
        set(&mut hidden, key(40), ATTR_VISIBLE_CHILDREN, elements(&[]));
        set(&mut hidden, key(40), ATTR_CHILDREN, elements(&[key(41)]));
        assert_eq!(why(&before(), &[hidden], |_| None), HIDDEN);

        let nothing: Says = |q| (q.1 == SNAPSHOT).then_some(KaValue::Null);
        assert_eq!(why(&before(), &[before()], nothing), NO_SNAPSHOT);
    }

    /// The list of the made-up chat, as a read by snapshot finds it.
    fn list_on(on: &Dump) -> List {
        let mut reading = SnapshotRead::after(on, false, true).unwrap();
        loop {
            let questions = reading.questions().iter();
            let answers = questions.map(|q| (*q, answer(on, *q))).collect();
            if reading.answered(answers).unwrap() {
                return reading.list().unwrap();
            }
        }
    }

    #[test]
    fn how_far_a_list_moved_comes_from_the_texts_that_are_still_there() {
        let old = before();
        let list = list_on(&old);
        // The name at the top isn't in it.
        assert_eq!(list.key, LIST);
        assert_eq!(list.texts, [10, 11, 12].map(key).into());
        let far = |now: &[(u64, &str, f64)]| moved(&old, &list, &chat(now));

        assert_eq!(
            far(&[(10, "First", 200.0), (11, "Second", 300.0)]),
            Some(0.0)
        );
        // Up, with one left over. Down. One that stays at the top of the list.
        assert_eq!(
            far(&[(20, "New", 100.0), (10, "First", 800.0)]),
            Some(600.0)
        );
        assert_eq!(far(&[(12, "Third", 150.0)]), Some(-250.0));
        assert_eq!(
            far(&[
                (10, "First", 200.0),
                (11, "Second", 50.0),
                (12, "Third", 150.0)
            ]),
            Some(-250.0)
        );
        // The same texts in other elements, and an element that has another text now.
        assert_eq!(
            far(&[(20, "First", 500.0), (21, "Second", 600.0)]),
            Some(300.0)
        );
        assert_eq!(
            far(&[(10, "Another", 500.0), (11, "One more", 900.0)]),
            None
        );
        // Nothing of it is left, except what stays at the top.
        assert_eq!(far(&[(20, "New", 300.0)]), None);
        assert_eq!(far(&[(10, "First", 200.0), (20, "New", 300.0)]), None);
        // Which of two that say the same moved, nobody knows.
        let twice = [(20, "First", 500.0), (21, "First", 700.0)];
        assert_eq!(far(&twice), None);
    }
}
