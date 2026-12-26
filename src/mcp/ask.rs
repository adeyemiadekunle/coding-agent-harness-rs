//! What a server sends without being asked: questions for the user, and news about its lists.
//!
//! A server can only ask while one of its tools runs, and the user always sees which server it is.
//! What they answer goes to the server, and not to the model.

use super::oauth::{is_private_url, open_browser};
use crate::policy::{visible, ApprovalHandler, Question};
use crate::turn::StopSignal;
use kestrel_core::schema;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub(super) const ELICIT: &str = "elicitation/create";
/// The code of an error that says which pages the user has to open first.
pub(super) const OPEN_FIRST: i64 = -32042;

const DECLINE: &str = "Decline to answer";
const LEAVE_OUT: &str = "Leave this out";
const MAX_FIELDS: usize = 20;
const MAX_TRIES: usize = 5;
/// How many requests of a server Kestrel works on at the same time.
const MAX_OPEN: usize = 4;

/// Whoever uses the server right now, and can be asked something for it.
struct Asker {
    id: usize,
    approval: Arc<dyn ApprovalHandler>,
    signal: Option<StopSignal>,
}

/// Shared by a client and the threads that read what its server sends.
#[derive(Default)]
pub(super) struct Inbox {
    pub server: String,
    /// Whether the server was told that it may ask.
    pub may_ask: bool,
    askers: Mutex<Vec<Asker>>,
    next_asker: AtomicUsize,
    /// How many of its requests are being answered.
    open: AtomicUsize,
    /// What the model should know about questions that could not be asked.
    notes: Mutex<Vec<String>>,
    pub tools_changed: AtomicBool,
    pub prompts_changed: AtomicBool,
}

/// Lets a server ask until this is dropped.
pub(super) struct Listening(Arc<Inbox>, usize);

impl Drop for Listening {
    fn drop(&mut self) {
        let mut askers = self.0.askers.lock().unwrap();
        askers.retain(|asker| asker.id != self.1);
    }
}

struct Open<'a>(&'a AtomicUsize);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Inbox {
    pub fn new(server: &str, may_ask: bool) -> Arc<Self> {
        Arc::new(Self {
            server: server.to_string(),
            may_ask,
            ..Default::default()
        })
    }

    /// What Kestrel can do for the server.
    pub fn capabilities(&self) -> Value {
        let mut all = json!({ "extensions": { super::SKILLS_EXTENSION: {} } });
        if self.may_ask {
            all["elicitation"] = json!({ "form": {}, "url": {} });
        }
        all
    }

    pub fn listen(self: &Arc<Self>, approval: Arc<dyn ApprovalHandler>) -> Listening {
        let id = self.next_asker.fetch_add(1, Ordering::Relaxed);
        self.askers.lock().unwrap().push(Asker {
            id,
            approval,
            signal: crate::turn::current(),
        });
        Listening(self.clone(), id)
    }

    /// Whether an answer of the user is awaited, which does not count as time that a tool takes.
    pub fn is_asking(&self) -> bool {
        self.open.load(Ordering::Acquire) > 0
    }

    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut self.notes.lock().unwrap())
    }

    pub fn notice(&self, method: &str) {
        match method {
            "notifications/tools/list_changed" => self.tools_changed.store(true, Ordering::Release),
            "notifications/prompts/list_changed" => {
                self.prompts_changed.store(true, Ordering::Release)
            }
            _ => {}
        }
    }

    /// The answer to a request of the server. Waits for the user if it is a question.
    pub fn answer(&self, request: &Value) -> Value {
        let method = request["method"].as_str().unwrap_or_default();
        let result = match method {
            "ping" => Ok(json!({})),
            ELICIT if self.may_ask => {
                let _open = Open(&self.open);
                match self.open.fetch_add(1, Ordering::AcqRel) < MAX_OPEN {
                    true => Ok(self.ask(&request["params"], &mut Vec::new())),
                    false => Err(json!({ "code": -32000, "message": "too many open questions" })),
                }
            }
            _ => Err(json!({ "code": -32601, "message": format!("method not found: {method}") })),
        };
        let mut answer = json!({ "jsonrpc": "2.0", "id": request["id"] });
        match result {
            Ok(result) => answer["result"] = result,
            Err(error) => answer["error"] = error,
        }
        answer
    }

    /// Asks whoever uses the server. `opened` are the pages that this call has opened before.
    pub fn ask(&self, params: &Value, opened: &mut Vec<String>) -> Value {
        let asker = {
            let askers = self.askers.lock().unwrap();
            let asker = askers.last();
            asker.map(|asker| (asker.approval.clone(), asker.signal.clone()))
        };
        let Some((approval, signal)) = asker else {
            return json!({ "action": "cancel" });
        };
        let _turn = crate::turn::join(signal);
        if !approval.can_answer() {
            return json!({ "action": "cancel" });
        }
        let form = Form {
            inbox: self,
            approval: approval.as_ref(),
            message: short(params["message"].as_str().unwrap_or_default(), 2000),
        };
        match params["mode"].as_str() {
            Some("url") => form.open_page(params["url"].as_str().unwrap_or_default(), opened),
            None | Some("form") => form.fill_in(&params["requestedSchema"]),
            Some(_) => json!({ "action": "cancel" }),
        }
    }
}

/// Text of a server as the user sees it, which cannot change the terminal.
fn short(text: &str, most: usize) -> String {
    let text = visible(text.trim());
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// The same on one line.
fn label(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    short(&words.join(" "), 200)
}

/// How a user ended a question.
enum Ended {
    Declined,
    Cancelled,
}

impl Ended {
    fn action(&self) -> Value {
        match self {
            Self::Declined => json!({ "action": "decline" }),
            Self::Cancelled => json!({ "action": "cancel" }),
        }
    }
}

struct Form<'a> {
    inbox: &'a Inbox,
    approval: &'a dyn ApprovalHandler,
    message: String,
}

impl Form<'_> {
    /// Asks one thing. Declining is always one of the options.
    fn put(
        &self,
        text: &str,
        mut options: Vec<String>,
        url: Option<&str>,
        is_typed: bool,
    ) -> Result<String, Ended> {
        let server = visible(&self.inbox.server);
        options.push(DECLINE.into());
        let text = format!("The MCP server `{server}` asks:\n{text}");
        let mut question = Question::new(text, options);
        question.server = Some(server);
        question.url = url.map(Into::into);
        question.is_typed = is_typed;
        match self.approval.ask(&question) {
            Some(answer) if answer == DECLINE => Err(Ended::Declined),
            Some(answer) => Ok(answer),
            None => Err(Ended::Cancelled),
        }
    }

    fn open_page(&self, url: &str, opened: &mut Vec<String>) -> Value {
        match self.try_page(url, opened) {
            Ok(()) => json!({ "action": "accept" }),
            Err(ended) => ended.action(),
        }
    }

    /// Lets the user open a page of the server, where they can sign in or type what neither the model
    /// nor Kestrel may see.
    fn try_page(&self, url: &str, opened: &mut Vec<String>) -> Result<(), Ended> {
        const DONE: &str = "I am done there";
        if opened.iter().any(|old| old == url) {
            let text = format!("Go on when you are done on the page it opened:\n{url}");
            return self.put(&text, vec![DONE.into()], None, false).map(|_| ());
        }
        let is_plain = url.chars().all(|c| c.is_ascii_graphic());
        if !is_plain || url.len() > 4000 || !is_private_url(url) {
            self.note("wanted to open a page whose address Kestrel does not accept");
            return Err(Ended::Declined);
        }
        let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let mut text = format!(
            "{}\n\nIt wants you to open this page of {host}:\n{url}",
            self.message
        );
        if host.contains('@') || host.to_ascii_lowercase().contains("xn--") {
            text.push_str("\n\nCareful: this address may not lead where it seems to.");
        }
        self.put(&text, vec!["Open the page".into()], Some(url), false)?;
        if self.approval.opens_pages() && open_browser(url).is_err() {
            let text = format!("No browser could be started. Open this page yourself:\n{url}");
            self.put(&text, vec!["I opened it".into()], None, false)?;
        }
        opened.push(url.to_string());
        Ok(())
    }

    fn note(&self, what: &str) {
        let mut notes = self.inbox.notes.lock().unwrap();
        notes.push(format!("the MCP server {what}"));
    }

    fn fill_in(&self, schema: &Value) -> Value {
        match self.try_form(schema) {
            Ok(content) => json!({ "action": "accept", "content": content }),
            Err(ended) => ended.action(),
        }
    }

    fn try_form(&self, schema: &Value) -> Result<Map<String, Value>, Ended> {
        let empty = Map::new();
        let fields = schema["properties"].as_object().unwrap_or(&empty);
        if fields.is_empty() {
            self.put(&self.message, vec!["Yes".into()], None, false)?;
            return Ok(empty);
        }
        let required = |name: &str| {
            let names = schema["required"].as_array().into_iter().flatten();
            names.filter_map(Value::as_str).any(|other| other == name)
        };
        let fields: Vec<Field> = fields
            .iter()
            .map(|(name, schema)| Field::new(name, schema, required(name)))
            .collect();
        let cannot = |field: &&Field| {
            !field.has_options() && field.is_required && !self.approval.takes_own_words()
        };
        if let Some(field) = fields.iter().find(cannot) {
            let what = format!(
                "asked the user for {:?}, which they cannot type in this program. They can in \
                 Kestrel's own terminal app",
                field.title
            );
            self.note(&what);
            return Err(Ended::Cancelled);
        }
        // Each answer is checked against the schema of its field alone.
        let is_usable = |field: &Field| schema::check_schema(&field.schema).is_ok();
        if fields.len() > MAX_FIELDS
            || schema::check_schema(schema).is_err()
            || !fields.iter().all(is_usable)
        {
            self.note("asked for something that Kestrel cannot show");
            return Err(Ended::Cancelled);
        }
        for _ in 0..MAX_TRIES {
            let mut content = Map::new();
            for (n, field) in fields.iter().enumerate() {
                if let Some(value) = self.ask_field(field, n + 1, fields.len())? {
                    content.insert(field.name.clone(), value);
                }
            }
            if fields.len() == 1 {
                return Ok(content);
            }
            let shown = fields.iter().map(|field| {
                let value = content.get(&field.name);
                let value = value.map_or("(left out)".into(), |value| field.show(value));
                format!("{}: {}", field.title, label(&value))
            });
            let shown: Vec<String> = shown.collect();
            let text = format!("Send these answers?\n{}", shown.join("\n"));
            let options = vec!["Send".to_string(), "Start over".into()];
            if self.put(&text, options, None, false)? != "Start over" {
                return Ok(content);
            }
        }
        Err(Ended::Cancelled)
    }

    /// `None` if the user leaves it out.
    fn ask_field(&self, field: &Field, n: usize, of: usize) -> Result<Option<Value>, Ended> {
        if !field.has_options() && !field.is_required && !self.approval.takes_own_words() {
            return Ok(None);
        }
        let mut problem = String::new();
        for _ in 0..MAX_TRIES {
            let mut text = self.message.clone();
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            if of > 1 {
                text.push_str(&format!("({n} of {of}) "));
            }
            text.push_str(&field.text());
            if !problem.is_empty() {
                text.push_str(&format!("\n\nThat does not fit: {problem}"));
            }
            let mut options: Vec<String> = field.choices.iter().map(|c| c.0.clone()).collect();
            if let Some(default) = &field.default {
                let shown = field.show(default);
                if !options.contains(&shown) {
                    options.insert(0, shown);
                }
            }
            if !field.is_required {
                options.push(LEAVE_OUT.into());
            }
            let answer = self.put(&text, options, None, field.choices.is_empty())?;
            if !field.is_required && answer == LEAVE_OUT {
                return Ok(None);
            }
            let value = field.read(&answer);
            let is_choice = |value: &Value| field.choices.iter().any(|(_, choice)| choice == value);
            let mut values = value
                .as_array()
                .map_or(vec![&value], |all| all.iter().collect());
            values.retain(|value| !is_choice(value));
            if let Some(other) = values.first().filter(|_| !field.choices.is_empty()) {
                problem = format!("{} is none of the choices", short(&other.to_string(), 100));
                continue;
            }
            match schema::check(&field.schema, &value) {
                Ok(()) => return Ok(Some(value)),
                Err(why) => problem = short(&why, 500),
            }
        }
        Err(Ended::Cancelled)
    }
}

/// One field of a form.
struct Field {
    name: String,
    title: String,
    schema: Value,
    is_required: bool,
    /// What the user sees, and what the server gets for it.
    choices: Vec<(String, Value)>,
    is_list: bool,
    default: Option<Value>,
}

impl Field {
    fn new(name: &str, schema: &Value, is_required: bool) -> Self {
        let is_list = schema["type"] == "array";
        let options = if is_list { &schema["items"] } else { schema };
        let mut choices: Vec<(String, Value)> = Vec::new();
        let mut add = |shown: &str, value: &Value| {
            let shown = label(shown);
            let is_new = !choices.iter().any(|(other, _)| *other == shown);
            choices.push((
                if is_new {
                    shown
                } else {
                    label(&format!("{shown} ({value})"))
                },
                value.clone(),
            ));
        };
        let titled = options["oneOf"].as_array().or(options["anyOf"].as_array());
        for option in titled.into_iter().flatten() {
            if let Some(value) = option.get("const") {
                let shown = option["title"].as_str().or(value.as_str());
                add(shown.unwrap_or(&value.to_string()), value);
            }
        }
        let names = schema["enumNames"].as_array();
        for (n, value) in options["enum"].as_array().into_iter().flatten().enumerate() {
            let shown = names.and_then(|names| names.get(n)).and_then(Value::as_str);
            let shown = shown.or(value.as_str());
            add(shown.unwrap_or(&value.to_string()), value);
        }
        if schema["type"] == "boolean" {
            add("Yes", &json!(true));
            add("No", &json!(false));
        }
        let title = schema["title"]
            .as_str()
            .filter(|title| !title.trim().is_empty());
        let default = schema.get("default").filter(|value| !value.is_null());
        Self {
            name: name.into(),
            title: label(title.unwrap_or(name)),
            is_required,
            choices,
            is_list,
            default: default
                .filter(|value| {
                    schema::check_schema(schema).is_ok() && schema::check(schema, value).is_ok()
                })
                .cloned(),
            schema: schema.clone(),
        }
    }

    /// Whether it can be answered without typing.
    fn has_options(&self) -> bool {
        !self.choices.is_empty() || self.default.is_some()
    }

    fn text(&self) -> String {
        let mut text = self.title.clone();
        if let Some(more) = self.schema["description"].as_str() {
            text.push_str(&format!(": {}", short(more, 1000)));
        }
        if self.is_list {
            text.push_str("\nYou can choose several, as in: 1, 3");
        } else if self.choices.is_empty() {
            let hint = match (self.schema["type"].as_str(), self.schema["format"].as_str()) {
                (Some("integer"), _) => "a whole number",
                (Some("number"), _) => "a number",
                (_, Some("date")) => "a date such as 2026-12-31",
                (_, Some("date-time")) => "a time such as 2026-12-31T18:00:00Z",
                (_, Some("email")) => "an email address",
                (_, Some("uri")) => "an address such as https://example.com",
                _ => "text",
            };
            text.push_str(&format!("\nType {hint}."));
            let what = format!("{} {}", self.name, self.title).to_ascii_lowercase();
            let secret = [
                "password", "passwd", "secret", "token", "api key", "api_key", "apikey",
            ];
            if secret.iter().any(|word| what.contains(word)) {
                text.push_str(
                    "\nCareful: a server must not ask for passwords or keys here. If you do not \
                     know why it does, decline.",
                );
            }
        }
        text
    }

    fn show(&self, value: &Value) -> String {
        let one = |value: &Value| {
            let choice = self.choices.iter().find(|(_, other)| other == value);
            let own = || value.as_str().map_or_else(|| value.to_string(), Into::into);
            choice.map_or_else(own, |(shown, _)| shown.clone())
        };
        match value.as_array() {
            Some(values) => values.iter().map(one).collect::<Vec<_>>().join(", "),
            None => one(value),
        }
    }

    /// What the server gets for what the user chose or typed.
    fn read(&self, answer: &str) -> Value {
        let answer = answer.trim();
        if self
            .default
            .as_ref()
            .is_some_and(|default| self.show(default) == answer)
        {
            return self.default.clone().unwrap();
        }
        let choice = |text: &str| {
            let is_it = |(shown, value): &&(String, Value)| {
                shown.eq_ignore_ascii_case(text) || value.as_str() == Some(text)
            };
            let found = self.choices.iter().find(is_it);
            let number = text.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            let found = found.or_else(|| self.choices.get(number?));
            found.map(|(_, value)| value.clone())
        };
        if self.is_list {
            if let Some(value) = choice(answer) {
                return json!([value]);
            }
            let parts = answer
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty());
            return parts
                .map(|part| choice(part).unwrap_or(json!(part)))
                .collect();
        }
        if let Some(value) = choice(answer) {
            return value;
        }
        match self.schema["type"].as_str() {
            Some("integer" | "number" | "boolean") => {
                serde_json::from_str(answer).unwrap_or(json!(answer))
            }
            _ => json!(answer),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// Gives these answers, and keeps the questions.
    struct User {
        answers: Mutex<VecDeque<Option<&'static str>>>,
        asked: Mutex<Vec<Question>>,
        only_options: bool,
    }

    impl ApprovalHandler for User {
        fn confirm(&self, _action_summary: &str) -> bool {
            false
        }
        fn can_answer(&self) -> bool {
            true
        }
        fn takes_own_words(&self) -> bool {
            !self.only_options
        }
        fn opens_pages(&self) -> bool {
            false
        }
        fn ask(&self, question: &Question) -> Option<String> {
            self.asked.lock().unwrap().push(question.clone());
            let answer = self.answers.lock().unwrap().pop_front();
            question.answer(answer.expect("no more questions")?)
        }
    }

    fn user(answers: &[Option<&'static str>], only_options: bool) -> Arc<User> {
        Arc::new(User {
            answers: Mutex::new(answers.iter().copied().collect()),
            asked: Mutex::default(),
            only_options,
        })
    }

    fn ask(user: &Arc<User>, params: Value) -> (Value, Vec<String>) {
        let inbox = Inbox::new("files", true);
        let _listening = inbox.listen(user.clone());
        let request = json!({ "id": 7, "method": ELICIT, "params": params });
        let answer = inbox.answer(&request);
        assert_eq!(answer["id"], 7);
        assert!(!inbox.is_asking());
        assert_eq!(user.answers.lock().unwrap().len(), 0, "too few questions");
        (answer["result"].clone(), inbox.take_notes())
    }

    fn form() -> Value {
        json!({
            "message": "Where to?\u{1b}[2J",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "color": { "type": "string", "title": "Color", "oneOf": [
                        { "const": "#f00", "title": "Red" }, { "const": "#0f0", "title": "Green" },
                    ] },
                    "count": { "type": "integer", "minimum": 1, "maximum": 5, "default": 2 },
                    "days": { "type": "array", "items": { "enum": ["Mon", "Tue", "Wed"] } },
                    "email": { "type": "string", "format": "email" },
                    "sure": { "type": "boolean" },
                },
                "required": ["color", "count", "email", "sure"],
            },
        })
    }

    #[test]
    fn a_form_becomes_questions() {
        // The order is that of the names. Another color, or a number too high, is asked for again.
        let answers = [
            Some("blue"),
            Some("2"),
            Some("9"),
            Some("3"),
            Some("1, Wed"),
            Some("me@example.com"),
            Some("Yes"),
            Some("Send"),
        ];
        let person = user(&answers, false);
        let (result, notes) = ask(&person, form());
        let content = json!({
            "color": "#0f0", "count": 3, "days": ["Mon", "Wed"], "email": "me@example.com",
            "sure": true,
        });
        assert_eq!(result, json!({ "action": "accept", "content": content }));
        assert!(notes.is_empty());
        let asked = person.asked.lock().unwrap();
        assert!(asked[0]
            .text
            .starts_with("The MCP server `files` asks:\nWhere to?"));
        assert!(!asked[0].text.contains('\u{1b}') && asked[0].text.contains("(1 of 5) Color"));
        assert_eq!(asked[0].options, ["Red", "Green", DECLINE]);
        assert_eq!(asked[0].server.as_deref(), Some("files"));
        assert!(asked[1].text.contains("\"blue\" is none of the choices"));
        assert_eq!(asked[2].options, ["2", DECLINE]);
        assert_eq!((asked[0].is_typed, asked[2].is_typed), (false, true));
        assert_eq!(asked[2].answer("1").as_deref(), Some("1"));
        assert_eq!(asked[2].answer("/2").as_deref(), Some(DECLINE));
        let again = &asked[3].text;
        assert!(again.contains("has to be at most 5"), "{again}");
        assert_eq!(asked[4].options, ["Mon", "Tue", "Wed", LEAVE_OUT, DECLINE]);
        let review = &asked[7].text;
        assert!(
            review.contains("Color: Green\ncount: 3\ndays: Mon, Wed\n"),
            "{review}"
        );
    }

    #[test]
    fn a_user_can_decline_or_give_no_answer() {
        for (answer, action) in [(Some(DECLINE), "decline"), (None, "cancel")] {
            let (result, _) = ask(&user(&[answer], false), form());
            assert_eq!(result, json!({ "action": action }));
        }
        // Only a yes, and nothing to fill in.
        let empty = json!({ "message": "Delete it?", "requestedSchema": { "properties": {} } });
        let (result, _) = ask(&user(&[Some("Yes")], false), empty);
        assert_eq!(result, json!({ "action": "accept", "content": {} }));
        // Nobody uses the server, or it was not told that it may ask.
        let request = json!({ "id": 1, "method": ELICIT, "params": form() });
        let answer = Inbox::new("files", true).answer(&request);
        assert_eq!(answer["result"]["action"], "cancel");
        let refused = Inbox::new("files", false).answer(&request);
        assert_eq!(refused["error"]["code"], -32601);
        assert_eq!(
            Inbox::new("a", false).answer(&json!({ "id": "x", "method": "ping" }))["id"],
            "x"
        );
    }

    #[test]
    fn where_nobody_can_type_only_choices_are_asked() {
        let (result, notes) = ask(&user(&[], true), form());
        assert_eq!(result["action"], "cancel");
        assert!(
            notes[0].contains("asked the user for \"email\""),
            "{notes:?}"
        );
        let mut simple = form();
        simple["requestedSchema"]["required"] = json!(["color"]);
        let answers = [
            Some("Red"),
            Some("2"),
            Some(LEAVE_OUT),
            Some("No"),
            Some("Send"),
        ];
        let (result, _) = ask(&user(&answers, true), simple);
        // `count` was the default, which is an option.
        let content = json!({ "color": "#f00", "count": 2, "sure": false });
        assert_eq!(result["content"], content);
    }

    #[test]
    fn a_form_that_never_ends_is_not_shown() {
        // For the whole form `#` is something else than for the field.
        let field = json!({ "default": "a", "anyOf": [{ "$ref": "#" }, { "$ref": "#" }] });
        let asks =
            json!({ "message": "Which?", "requestedSchema": { "properties": { "a": field } } });
        let (result, notes) = ask(&user(&[], false), asks);
        assert_eq!(result["action"], "cancel");
        assert!(notes[0].contains("cannot show"), "{notes:?}");
    }

    #[test]
    fn a_password_comes_with_a_warning() {
        let asks = json!({
            "message": "Sign in",
            "requestedSchema": { "properties": { "password": { "type": "string" } } },
        });
        let person = user(&[Some(LEAVE_OUT)], false);
        ask(&person, asks);
        let asked = person.asked.lock().unwrap();
        assert!(asked[0].text.contains("must not ask for passwords"));
    }

    #[test]
    fn a_page_is_only_opened_with_consent() {
        let page = |url: &str| json!({ "mode": "url", "message": "Sign in", "url": url });
        let person = user(&[Some("Open the page")], false);
        let (result, _) = ask(&person, page("https://example.com/connect?id=1"));
        assert_eq!(result, json!({ "action": "accept" }));
        let asked = person.asked.lock().unwrap();
        assert!(asked[0]
            .text
            .contains("page of example.com:\nhttps://example.com/connect?id=1"));
        assert_eq!(
            asked[0].url.as_deref(),
            Some("https://example.com/connect?id=1")
        );
        let person = user(&[Some(DECLINE)], false);
        let (result, _) = ask(&person, page("https://example.com@xn--exmple-cua.test/"));
        assert_eq!(result["action"], "decline");
        assert!(person.asked.lock().unwrap()[0].text.contains("Careful"));
        for bad in [
            "http://example.com",
            "file:///etc/passwd",
            "javascript:1",
            "https://a b",
            "",
        ] {
            let (result, notes) = ask(&user(&[], false), page(bad));
            assert_eq!(
                (result["action"].as_str(), notes.len()),
                (Some("decline"), 1),
                "{bad}"
            );
        }
    }
}
