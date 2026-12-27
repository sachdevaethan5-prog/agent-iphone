// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 sachdevaethan5-prog
//
// Not part of agent-iphone 0.4.31. Added on 2026-12-24.

//! Reading the screen after a drag by asking about single elements, which takes the phone a fifth
//! of the time of a whole dump.
//!
//! Questions go to the app that was in front in the last whole dump, so they can't show what came
//! in front of it. This only decides what to ask and whether the answers can be trusted. Every
//! doubt ends in a whole dump:
//!
//! - Another app is in front once everything is read, or none, like on a locked phone. That's the
//!   question the phone starts a whole dump with, so a whole one wouldn't know better.
//! - Nothing moved: the end of the list, or something in front of it that took the drag.
//! - The keyboard is up, or it was and wouldn't be missed in the answers: a drag can put it away.
//! - It's still moving when all the answers are in: they're from different moments.
//! - The screen was turned, or there's far more on it than fits on one.
//!
//! A text, its value and its position are always asked together. What's kept from the last reading
//! (role, traits, hint) is only kept for an element that still has the same text.

use std::collections::{HashMap, HashSet};

use crate::ax_archive::KaValue;
use crate::ax_tree::{
    ATTR_CHILDREN, ATTR_FRAME, ATTR_LABEL, ATTR_ROLE, ATTR_TRAITS, ATTR_VALUE,
    ATTR_VISIBLE_CHILDREN, Dump, DumpKind, HEADER_TRAIT, IMAGE_TRAIT, IS_EDITING_TRAIT,
    KEYBOARD_KEY_TRAIT, LINK_TRAIT, ObjKey, PLAYS_SOUND_TRAIT, RawElement, STATIC_TEXT_TRAIT,
    SUMMARY_TRAIT, children_of, frame_of, trimmed_text,
};

pub(crate) type Question = (ObjKey, i64);
pub(crate) type Answers = HashMap<Question, KaValue>;
/// Why a whole dump is needed instead. Never has a word from the phone in it.
pub(crate) type Why = &'static str;

/// An element without a text has something in it that it doesn't call visible.
pub(crate) const HIDDEN: Why = "more in an element than it shows";

/// Asking in another way wouldn't change these.
pub(crate) const ANOTHER_APP: Why = "another app in front";
pub(crate) const KEYBOARD: Why = "keyboard";
pub(crate) const TURNED: Why = "turned";
pub(crate) const TOO_MUCH: Why = "too much on it";

/// Not an attribute: which app is in front, asked with that app's key.
pub(crate) const FRONT: i64 = 0;

/// Far more than a screenful, and deeper than any list.
pub(crate) const MOST_ELEMENTS: usize = 150;
const MOST_ROUNDS: usize = 12;

/// Everything a screen is built from. The position comes first, so that the positions of a round
/// are as old as anything in it.
const EVERYTHING: [i64; 6] = [
    ATTR_FRAME,
    ATTR_LABEL,
    ATTR_VALUE,
    ATTR_ROLE,
    ATTR_TRAITS,
    ATTR_VISIBLE_CHILDREN,
];
/// Traits that don't change by themselves. Anything else can be selected or switched off.
const FIXED: u64 =
    STATIC_TEXT_TRAIT | HEADER_TRAIT | LINK_TRAIT | IMAGE_TRAIT | SUMMARY_TRAIT | PLAYS_SOUND_TRAIT;

/// One reading in rounds: ask `questions`, hand the answers to `answered`, until it says it's done.
pub(crate) trait Rounds {
    fn questions(&self) -> &[Question];
    /// Take the answers to all of `questions`. `true` when the reading is complete.
    fn answered(&mut self, got: Answers) -> Result<bool, Why>;
    fn into_dump(self) -> Dump;
    /// What made this reading end in [`HIDDEN`].
    fn hidden(self) -> Vec<ObjKey>;
}

/// See [`Rounds`].
pub(crate) struct QuickRead<'a> {
    last: &'a Dump,
    now: Dump,
    asking: Vec<Question>,
    seen: HashSet<ObjKey>,
    rounds: usize,
    /// All is read, and it's being asked whether it's still like that.
    checking: bool,
    /// Ask which app is in front. Only a phone that never says isn't asked.
    ask_front: bool,
    /// Whole dumps of this app were seen to leave out what an element doesn't call visible.
    leaves_out: bool,
    /// Such things, in elements without a text.
    hidden: Vec<ObjKey>,
}

impl<'a> QuickRead<'a> {
    pub(crate) fn after(last: &'a Dump, leaves_out: bool, ask_front: bool) -> Result<Self, Why> {
        if last.applications.is_empty() {
            return Err("no app");
        }
        // This follows what each element calls visible. A keyboard that can't be reached that way in
        // the last reading could still be there without showing up in the answers.
        let mut typing = last.elements.iter().filter(|(_, e)| is_typing(e));
        if let Some(first) = typing.next() {
            let reached = reached(last);
            if !typing.chain([first]).all(|(k, _)| reached.contains(k)) {
                return Err(KEYBOARD);
            }
        }
        let mut now = Dump::new(DumpKind::Initial, last.dump_type.clone());
        now.applications = last.applications.clone();
        Ok(Self {
            last,
            now,
            asking: last
                .applications
                .iter()
                .flat_map(|k| [ATTR_FRAME, ATTR_VISIBLE_CHILDREN].map(|a| (*k, a)))
                .collect(),
            seen: last.applications.iter().copied().collect(),
            rounds: 0,
            checking: false,
            ask_front,
            leaves_out,
            hidden: Vec::new(),
        })
    }

    /// Everything is in. Did the drag move this app's own things, and are they at rest?
    fn check(&mut self) -> Result<(), Why> {
        let others = || {
            let apps = &self.now.applications;
            self.now.order.iter().filter(|k| !apps.contains(k))
        };
        let moved: Vec<ObjKey> = others()
            .filter(|k| {
                let now = frame_of(&self.now.elements[k]);
                now.is_some() && now != self.last.elements.get(k).and_then(frame_of)
            })
            .copied()
            .collect();
        let (Some(first), Some(end)) = (moved.first(), moved.last()) else {
            return Err("nothing moved");
        };
        let mut asking: Vec<Question> = vec![(*first, ATTR_FRAME)];
        if end != first {
            asking.push((*end, ATTR_FRAME));
        }
        asking.extend(
            self.now
                .applications
                .iter()
                .map(|k| (*k, ATTR_VISIBLE_CHILDREN)),
        );
        // A whole dump may also show what's in an element that calls none of it visible.
        asking.extend(
            others()
                .filter(|_| !self.leaves_out)
                .filter(|k| {
                    let e = &self.now.elements[k];
                    text(e).is_none() && children_of(e, false).is_empty()
                })
                .map(|k| (*k, ATTR_CHILDREN)),
        );
        if self.ask_front {
            asking.push((self.now.applications[0], FRONT));
        }
        self.asking = asking;
        self.checking = true;
        Ok(())
    }

    fn still(&mut self, (key, attribute): &Question, answer: KaValue) -> bool {
        let mut again = RawElement::default();
        again.attrs.insert(*attribute, answer);
        let was = &self.now.elements[key];
        match *attribute {
            ATTR_FRAME => frame_of(&again) == frame_of(was),
            ATTR_CHILDREN => {
                self.hidden.extend(children_of(&again, false));
                true
            }
            _ => children_of(&again, false) == children_of(was, false),
        }
    }
}

impl Rounds for QuickRead<'_> {
    fn questions(&self) -> &[Question] {
        &self.asking
    }

    fn into_dump(self) -> Dump {
        self.now
    }

    fn hidden(self) -> Vec<ObjKey> {
        self.hidden
    }

    fn answered(&mut self, mut got: Answers) -> Result<bool, Why> {
        let asked = std::mem::take(&mut self.asking);
        if self.checking {
            for q in &asked {
                let answer = got.remove(q).ok_or("an answer is missing")?;
                if q.1 == FRONT {
                    if !is_front(q.0, &answer) {
                        return Err(ANOTHER_APP);
                    }
                } else if !self.still(q, answer) {
                    return Err("still moving");
                }
            }
            return match self.hidden.is_empty() {
                true => Ok(true),
                false => Err(HIDDEN),
            };
        }
        self.rounds += 1;
        for questions in asked.chunk_by(|a, b| a.0 == b.0) {
            let key = questions[0].0;
            let old = self.last.elements.get(&key);
            let app = self.now.applications.contains(&key);
            let el = self.now.touch(key);
            for q in questions {
                el.attrs
                    .insert(q.1, got.remove(q).ok_or("an answer is missing")?);
            }
            if app {
                el.is_application = true;
                let old = old.ok_or("no app")?;
                if frame_of(el) != frame_of(old) {
                    return Err(TURNED);
                }
                keep(el, old);
            } else if !questions.iter().any(|q| q.1 == ATTR_VISIBLE_CHILDREN) {
                match old {
                    Some(old) if text(el) == text(old) => keep(el, old),
                    // The same element now has another text on it, so it can be anything.
                    _ => {
                        self.asking.extend(
                            [ATTR_ROLE, ATTR_TRAITS, ATTR_VISIBLE_CHILDREN].map(|a| (key, a)),
                        );
                        continue;
                    }
                }
            }
            if is_typing(el) {
                return Err(KEYBOARD);
            }
            for child in children_of(el, false) {
                if self.seen.insert(child) {
                    self.asking.extend(to_ask(self.last, child));
                }
            }
        }
        if self.seen.len() > MOST_ELEMENTS || self.rounds > MOST_ROUNDS {
            return Err(TOO_MUCH);
        }
        if self.asking.is_empty() {
            self.check()?;
        }
        Ok(false)
    }
}

/// What tells whether the app of a reading is still there as it was. A phone that's locked on its
/// home screen has the same app in front, but other things right under it.
pub(crate) fn still_there(last: &Dump) -> [Question; 2] {
    [FRONT, ATTR_VISIBLE_CHILDREN].map(|attribute| (last.applications[0], attribute))
}

/// Whether these are the answers to [`still_there`] from a screen that has changed nothing.
pub(crate) fn is_still_there(last: &Dump, answers: Answers) -> bool {
    answers.into_iter().all(|((app, attribute), answer)| {
        if attribute == FRONT {
            return is_front(app, &answer);
        }
        let mut again = RawElement::default();
        again.attrs.insert(attribute, answer);
        let was = last.elements.get(&app);
        was.is_some_and(|was| children_of(&again, false) == children_of(was, false))
    })
}

/// A key of the keyboard, or a field that's being typed in.
pub(crate) fn is_typing(e: &RawElement) -> bool {
    traits(e) & (KEYBOARD_KEY_TRAIT | IS_EDITING_TRAIT) != 0
}

/// What a quick reading of this same screen would come by.
pub(crate) fn reached(on: &Dump) -> HashSet<ObjKey> {
    let mut seen = HashSet::new();
    let mut open = on.applications.clone();
    while let Some(k) = open.pop() {
        if seen.insert(k)
            && let Some(e) = on.elements.get(&k)
        {
            open.extend(children_of(e, false));
        }
    }
    seen
}

/// Whether the answer to [`FRONT`] is this app.
pub(crate) fn is_front(app: ObjKey, answer: &KaValue) -> bool {
    ObjKey::from_ka(answer).is_some_and(|front| front.pid == app.pid)
}

/// What to ask about an element. Less for one that had a text and nothing in it.
fn to_ask(last: &Dump, key: ObjKey) -> Vec<Question> {
    let known = last
        .elements
        .get(&key)
        .filter(|e| !e.is_application && text(e).is_some() && children_of(e, false).is_empty());
    let attributes = match known {
        Some(e) if traits(e) & !FIXED == 0 => &EVERYTHING[..3],
        Some(_) => &[ATTR_FRAME, ATTR_LABEL, ATTR_VALUE, ATTR_TRAITS][..],
        None => &EVERYTHING[..],
    };
    attributes.iter().map(|a| (key, *a)).collect()
}

/// Fill in what wasn't asked. The list of all children isn't: it would be from before the drag.
pub(crate) fn keep(el: &mut RawElement, old: &RawElement) {
    for (a, v) in old.attrs.iter().filter(|(a, _)| **a != ATTR_CHILDREN) {
        el.attrs.entry(*a).or_insert_with(|| v.clone());
    }
}

pub(crate) fn text(e: &RawElement) -> Option<String> {
    trimmed_text(e.attrs.get(&ATTR_LABEL))
}

pub(crate) fn traits(e: &RawElement) -> u64 {
    e.attrs
        .get(&ATTR_TRAITS)
        .and_then(KaValue::as_u64)
        .unwrap_or(0)
}

/// A made-up chat, and what a phone that shows it would send.
#[cfg(test)]
pub(crate) mod made_up {
    use std::collections::BTreeMap;

    use super::*;
    use crate::ax_archive::{KaKey, KaObject};
    use crate::ax_tree::{BUTTON_TRAIT, REQUEST_APPLICATION, REQUEST_BATCH};
    use crate::snapshot_read::{BUNDLE_ID, SNAPSHOT};

    pub(crate) const APP: ObjKey = key(1);
    pub(crate) const HEADER: ObjKey = key(2);

    pub(crate) const fn key(object_id: u64) -> ObjKey {
        ObjKey { pid: 42, object_id }
    }

    fn object(class_name: &str, fields: &[(&str, KaValue)]) -> KaValue {
        KaValue::Object(KaObject {
            class_name: class_name.into(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        })
    }

    pub(crate) fn element(k: ObjKey) -> KaValue {
        object(
            "AXPTranslationObject",
            &[
                ("pid", KaValue::Int(k.pid)),
                ("objectID", KaValue::UInt(k.object_id)),
            ],
        )
    }

    pub(crate) fn rect(x: f64, y: f64, w: f64, h: f64) -> KaValue {
        let r = KaValue::String(format!("{{{{{x}, {y}}}, {{{w}, {h}}}}}"));
        object("NSValue", &[("NS.rectval", r)])
    }

    pub(crate) fn elements(keys: &[ObjKey]) -> KaValue {
        KaValue::Array(keys.iter().copied().map(element).collect())
    }

    /// Put an element into `parent`.
    pub(crate) fn add(d: &mut Dump, parent: ObjKey, k: ObjKey, label: Option<&str>, y: f64) {
        let mut inside = children_of(&d.elements[&parent], false);
        inside.push(k);
        for a in [ATTR_VISIBLE_CHILDREN, ATTR_CHILDREN] {
            d.touch(parent).attrs.insert(a, elements(&inside));
        }
        let label = label.map_or(KaValue::Null, |l| KaValue::String(l.into()));
        d.touch(k).attrs = BTreeMap::from([
            (ATTR_FRAME, rect(16.0, y, 220.0, 40.0)),
            (ATTR_LABEL, label),
            (ATTR_ROLE, KaValue::Int(0)),
            (ATTR_TRAITS, KaValue::UInt(STATIC_TEXT_TRAIT)),
        ]);
    }

    /// What a phone sends for a screen that gives accessibility nothing.
    pub(crate) fn nothing() -> Dump {
        Dump::new(DumpKind::Initial, "AXPTreeDumpTypeInitialDump".into())
    }

    /// An app that has nothing in it.
    pub(crate) fn bare() -> Dump {
        let mut d = nothing();
        d.applications.push(APP);
        let app = d.touch(APP);
        app.is_application = true;
        app.attrs = BTreeMap::from([
            (ATTR_FRAME, rect(0.0, 0.0, 440.0, 956.0)),
            (ATTR_LABEL, KaValue::String("Messages".into())),
        ]);
        d
    }

    /// Texts at their heights, under a header that stays where it is.
    pub(crate) fn chat(texts: &[(u64, &str, f64)]) -> Dump {
        let mut d = bare();
        add(&mut d, APP, HEADER, Some("Someone"), 60.0);
        let bits = KaValue::UInt(BUTTON_TRAIT);
        d.touch(HEADER).attrs.insert(ATTR_TRAITS, bits);
        for (id, label, y) in texts {
            add(&mut d, APP, key(*id), Some(label), *y);
        }
        d
    }

    /// The list every text with a number from 10 on is in, which only a snapshot shows. It's in a
    /// view that scrolls too.
    pub(crate) const LIST: ObjKey = key(90);
    const AROUND_IT: ObjKey = key(91);

    fn snapshot_of(on: &Dump, k: ObjKey) -> KaValue {
        let node = |k: ObjKey, attributes: Vec<(i64, KaValue)>, children: Vec<KaValue>| {
            let numbers = attributes.into_iter().map(|(n, v)| (KaKey::Int(n), v));
            let fields = [
                ("UIAccessibilitySnapshotKeyElement", element(k)),
                (
                    "UIAccessibilitySnapshotKeyAttributes",
                    KaValue::Dict(numbers.collect()),
                ),
                (
                    "UIAccessibilitySnapshotKeyChildren",
                    KaValue::Array(children),
                ),
            ];
            let fields = fields.map(|(k, v)| (KaKey::String(k.into()), v));
            KaValue::Dict(fields.into())
        };
        let Some(e) = on.elements.get(&k) else {
            return KaValue::Null;
        };
        // Nobody can look into what belongs to another app.
        let inside = children_of(e, false);
        let inside = inside.into_iter().filter(|c| c.pid == k.pid);
        let (rows, rest): (Vec<_>, Vec<_>) =
            inside.partition(|c| e.is_application && c.object_id >= 10);
        let all = |keys: Vec<ObjKey>| keys.into_iter().map(|c| snapshot_of(on, c)).collect();
        let mut children: Vec<KaValue> = all(rest);
        if !rows.is_empty() {
            let list = node(LIST, vec![(5058, KaValue::Int(32))], all(rows));
            let around = vec![(5058, KaValue::Int(46))];
            children.push(node(AROUND_IT, around, vec![list]));
        }
        let about = [
            (2001, ATTR_LABEL),
            (2003, ATTR_FRAME),
            (2004, ATTR_TRAITS),
            (2006, ATTR_VALUE),
        ];
        let about = about.map(|(n, a)| (n, e.attrs.get(&a).cloned().unwrap_or(KaValue::Null)));
        node(k, about.into(), children)
    }

    /// What the phone answers about its screen. An element that isn't on it has nothing.
    pub(crate) fn answer(on: &Dump, (k, attribute): Question) -> KaValue {
        match attribute {
            SNAPSHOT => return snapshot_of(on, k),
            BUNDLE_ID => return KaValue::String("com.apple.MobileSMS".into()),
            _ => {}
        }
        if attribute == FRONT {
            return on
                .applications
                .first()
                .map_or(KaValue::Null, |k| element(*k));
        }
        let e = on.elements.get(&k);
        e.and_then(|e| e.attrs.get(&attribute))
            .cloned()
            .unwrap_or(KaValue::Null)
    }

    fn put(objects: &mut Vec<plist::Value>, v: plist::Value) -> plist::Value {
        objects.push(v);
        plist::Value::Uid(plist::Uid::new(objects.len() as u64 - 1))
    }

    fn write(o: &mut Vec<plist::Value>, v: &KaValue) -> plist::Value {
        use plist::Value as P;
        let class = |o: &mut Vec<P>, name: &str| {
            let names = P::Array(vec![P::String(name.into())]);
            let c = [("$classname", P::String(name.into())), ("$classes", names)];
            put(
                o,
                P::Dictionary(c.map(|(k, v)| (k.to_string(), v)).into_iter().collect()),
            )
        };
        let fields: Vec<(String, P)> = match v {
            KaValue::String(s) => return put(o, P::String(s.clone())),
            KaValue::UInt(n) => return put(o, P::Integer((*n).into())),
            KaValue::Int(n) => return put(o, P::Integer((*n).into())),
            KaValue::Bool(b) => return put(o, P::Boolean(*b)),
            KaValue::Array(a) => {
                let items = a.iter().map(|v| write(o, v)).collect();
                vec![
                    ("NS.objects".into(), P::Array(items)),
                    ("$class".into(), class(o, "NSArray")),
                ]
            }
            KaValue::Dict(d) => {
                let keys = d.iter().map(|(k, _)| match k.as_str() {
                    Some(k) => put(o, P::String(k.into())),
                    None => put(o, P::Integer(k.as_i64().expect("a number").into())),
                });
                let keys = keys.collect();
                let values = d.iter().map(|(_, v)| write(o, v)).collect();
                vec![
                    ("NS.keys".into(), P::Array(keys)),
                    ("NS.objects".into(), P::Array(values)),
                    ("$class".into(), class(o, "NSDictionary")),
                ]
            }
            KaValue::Object(x) => {
                let fields = x.fields.iter().map(|(k, v)| (k.clone(), write(o, v)));
                let mut fields: Vec<_> = fields.collect();
                fields.push(("$class".into(), class(o, &x.class_name)));
                fields
            }
            _ => return P::Uid(plist::Uid::new(0)),
        };
        put(o, P::Dictionary(fields.into_iter().collect()))
    }

    fn sent(v: &KaValue) -> Vec<u8> {
        use plist::Value as P;
        let mut objects = vec![P::String("$null".into())];
        let root = write(&mut objects, v);
        let dict = |v: Vec<(&str, P)>| {
            P::Dictionary(v.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        };
        let all = dict(vec![
            ("$version", P::Integer(100_000.into())),
            ("$archiver", P::String("NSKeyedArchiver".into())),
            ("$top", dict(vec![("root", root)])),
            ("$objects", P::Array(objects)),
        ]);
        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, &all).unwrap();
        bytes
    }

    /// The answer to a request of this kind. Only one about an attribute says which element it's
    /// about.
    pub(crate) fn sent_value(value: KaValue, q: Question, request: i64) -> Vec<u8> {
        let mut fields = vec![
            ("resultData", value),
            ("associatedRequestType", KaValue::Int(request)),
            ("attribute", KaValue::Int(q.1)),
        ];
        if q.1 != 0 {
            fields.push(("associatedTranslationObject", element(q.0)));
        }
        sent(&object("AXPTranslatorResponse", &fields))
    }

    pub(crate) fn sent_dump(d: &Dump) -> Vec<u8> {
        let entry = |request: i64, k: ObjKey, data: KaValue| {
            object(
                "AXPTranslatorResponse",
                &[
                    ("associatedRequestType", KaValue::Int(request)),
                    ("associatedTranslationObject", element(k)),
                    ("resultData", data),
                ],
            )
        };
        let apps = d.applications.iter();
        let mut tree: Vec<_> = apps
            .map(|k| entry(REQUEST_APPLICATION, *k, element(*k)))
            .collect();
        tree.extend(d.order.iter().map(|k| {
            let attrs = d.elements[k].attrs.iter();
            let attrs = attrs.map(|(a, v)| (KaKey::Int(*a), v.clone())).collect();
            entry(REQUEST_BATCH, *k, KaValue::Dict(attrs))
        }));
        let dump = [
            ("treeDump", KaValue::Array(tree)),
            ("treeDumpType", KaValue::String(d.dump_type.clone())),
        ];
        let dump = object("AXPTreeDump", &dump);
        sent(&object("AXPTranslatorResponse", &[("resultData", dump)]))
    }
}

#[cfg(test)]
mod tests {
    use super::made_up::*;
    use super::*;
    use crate::ax_tree::{BUTTON_TRAIT, TEXT_ENTRY_TRAIT, build_screen};

    /// A quick read of a phone that shows something else for each round of questions, and stays on
    /// the last. Also how many questions it took.
    fn read(last: &Dump, screens: &[Dump]) -> Result<(Dump, usize), Why> {
        let mut reading = QuickRead::after(last, false, true)?;
        let mut asked = 0;
        for round in 0.. {
            let on = &screens[round.min(screens.len() - 1)];
            let questions = reading.questions().to_vec();
            asked += questions.len();
            let answers = questions.iter().map(|q| (*q, answer(on, *q))).collect();
            if reading.answered(answers)? {
                break;
            }
        }
        Ok((reading.into_dump(), asked))
    }

    fn why(last: &Dump, screens: &[Dump]) -> Why {
        read(last, screens).map(|_| ()).unwrap_err()
    }

    fn before() -> Dump {
        chat(&[
            (10, "First", 200.0),
            (11, "Second", 300.0),
            (12, "Third", 400.0),
        ])
    }

    #[test]
    fn quick_read_after_a_drag_is_the_same_as_a_whole_dump() {
        // Two went on, one left, one is new, and one element now has another text and is a button.
        let mut after = chat(&[
            (13, "Zeroth", 200.0),
            (10, "First", 500.0),
            (11, "Second", 600.0),
            (12, "Load more", 700.0),
        ]);
        let bits = KaValue::UInt(BUTTON_TRAIT);
        after.touch(key(12)).attrs.insert(ATTR_TRAITS, bits);
        let (quick, asked) = read(&before(), std::slice::from_ref(&after)).unwrap();
        assert_eq!(
            build_screen(&quick, false, false),
            build_screen(&after, false, false)
        );
        // The app 2, a new element 6, the reused one 3 + 3, the header 4, two texts 3 each, 3 to
        // see that nothing moves any more, and which app is in front.
        assert_eq!(asked, 2 + 6 + 6 + 4 + 2 * 3 + 3 + 1);
    }

    #[test]
    fn quick_read_finds_what_is_inside_other_elements() {
        let mut last = before();
        add(&mut last, APP, key(20), None, 100.0);
        let mut after = chat(&[(10, "First", 500.0)]);
        // Without a text it could hold anything now, although it was empty.
        add(&mut after, APP, key(20), None, 100.0);
        add(&mut after, key(20), key(21), Some("Inside"), 110.0);
        // The same text, in an element that had another one and nothing in it.
        add(&mut after, APP, key(12), Some("A reply"), 700.0);
        add(&mut after, key(12), key(22), Some("1 Reply"), 740.0);
        let (quick, _) = read(&last, std::slice::from_ref(&after)).unwrap();
        assert_eq!(
            build_screen(&quick, false, false),
            build_screen(&after, false, false)
        );
    }

    #[test]
    fn quick_read_gives_up_when_the_drag_moved_nothing() {
        // The end of the list, or an alert that took the drag: the app behind it says the same.
        assert_eq!(why(&before(), &[before()]), "nothing moved");
        // Its own changes aren't movement.
        let edited = chat(&[
            (10, "First, edited", 200.0),
            (11, "Second", 300.0),
            (12, "Third", 400.0),
        ]);
        assert_eq!(why(&before(), &[edited]), "nothing moved");
    }

    #[test]
    fn quick_read_never_mixes_a_list_that_is_still_moving() {
        let at = |y: f64| {
            chat(&[
                (10, "First", y),
                (11, "Second", y + 100.0),
                (12, "Third", y + 200.0),
            ])
        };
        assert!(read(&before(), &[at(300.0)]).is_ok());
        // It glides on after the positions were asked.
        assert_eq!(
            why(&before(), &[at(300.0), at(310.0), at(320.0)]),
            "still moving"
        );
        // Nothing moves, and a text came in at the end.
        let more = chat(&[
            (10, "First", 300.0),
            (11, "Second", 400.0),
            (12, "Third", 500.0),
            (13, "Fourth", 600.0),
        ]);
        assert_eq!(
            why(&before(), &[at(300.0), at(300.0), more]),
            "still moving"
        );
    }

    #[test]
    fn quick_read_never_shows_an_app_that_is_not_in_front() {
        // The drag moved the app's list. While that was read, another app came in front, and the
        // old one still answers about its own things as if nothing had happened.
        let after = chat(&[(10, "First", 500.0)]);
        let mut switched = after.clone();
        let other = ObjKey {
            pid: 7,
            object_id: 1,
        };
        switched.applications = vec![other];
        // Or the phone was locked, and it says that none is.
        let mut locked = after.clone();
        locked.applications.clear();
        for front in [switched, locked] {
            assert_eq!(
                why(&before(), &[after.clone(), front]),
                "another app in front"
            );
        }
        assert!(read(&before(), &[after]).is_ok());
    }

    /// The field at the bottom, with the keyboard under it or not.
    fn with_field(mut on: Dump, typing: bool) -> Dump {
        let (field, keys, q) = (key(30), key(31), key(32));
        let (y, bits) = match typing {
            true => (580.0, TEXT_ENTRY_TRAIT | IS_EDITING_TRAIT),
            false => (880.0, TEXT_ENTRY_TRAIT),
        };
        add(&mut on, APP, field, Some("Message"), y);
        let mut set = |k, bits| on.touch(k).attrs.insert(ATTR_TRAITS, KaValue::UInt(bits));
        set(field, bits);
        if typing {
            add(&mut on, APP, keys, None, 640.0);
            add(&mut on, keys, q, Some("Q"), 650.0);
            let bits = KaValue::UInt(KEYBOARD_KEY_TRAIT);
            on.touch(q).attrs.insert(ATTR_TRAITS, bits);
        }
        on
    }

    #[test]
    fn quick_read_goes_on_when_the_keyboard_went_away() {
        let after = || chat(&[(10, "First", 500.0)]);
        let typing = with_field(before(), true);
        let gone = with_field(after(), false);
        let (quick, _) = read(&typing, std::slice::from_ref(&gone)).unwrap();
        let screen = build_screen(&quick, false, false);
        assert_eq!(screen, build_screen(&gone, false, false));
        assert!(
            !screen
                .elements
                .iter()
                .any(|e| e.label.as_deref() == Some("Q"))
        );

        // It's still there, or only the field says so, or it came up just now.
        let still = with_field(after(), true);
        assert_eq!(why(&typing, std::slice::from_ref(&still)), "keyboard");
        let mut elsewhere = still.clone();
        for k in [31, 32] {
            elsewhere.elements.remove(&key(k));
        }
        assert_eq!(why(&typing, &[elsewhere]), "keyboard");
        assert_eq!(why(&with_field(before(), false), &[still]), "keyboard");

        // Nobody calls its keys visible, so they'd be missing in the answers either way.
        let mut unseen = typing;
        unseen.touch(key(31)).attrs.clear();
        assert_eq!(why(&unseen, &[gone]), "keyboard");
    }

    #[test]
    fn quick_read_leaves_turned_screens_and_long_lists_to_a_whole_dump() {
        let after = chat(&[(10, "First", 500.0)]);
        let mut turned = after.clone();
        let frame = rect(0.0, 0.0, 956.0, 440.0);
        turned.touch(APP).attrs.insert(ATTR_FRAME, frame);
        assert_eq!(why(&before(), &[turned]), "turned");

        let texts: Vec<_> = (0..200).map(|i| (100 + i, "Row", i as f64)).collect();
        assert_eq!(why(&before(), &[chat(&texts)]), "too much on it");

        // A whole dump would also show what this one has in it.
        let mut hidden = after;
        add(&mut hidden, APP, key(40), None, 300.0);
        let inside = elements(&[key(41)]);
        hidden.touch(key(40)).attrs.insert(ATTR_CHILDREN, inside);
        assert_eq!(why(&before(), &[hidden]), HIDDEN);
    }

    #[test]
    fn quick_read_needs_every_answer() {
        let last = before();
        let mut reading = QuickRead::after(&last, false, true).unwrap();
        assert!(reading.answered(Answers::new()).is_err());
    }
}
