// tests/api.rs
use junc_opt::{Fields, GET, POST};

// The trait the derives implement. It has to be defined here (or in a normal
// library crate), because a proc-macro crate can only export macros.
trait ApiCommand {
    type Reply;
    fn method(&self) -> &'static str;
    fn url(&self) -> String;
    fn headers(&self) -> Vec<(&'static str, String)>;
    fn body(&self) -> Option<String>;

    // what the request would look like on the wire
    fn describe(&self) -> String {
        match self.body() {
            Some(body) => format!("{} {}\n{}", self.method(), self.url(), body),
            None => format!("{} {}", self.method(), self.url()),
        }
    }
}

// GET: the fields become the query string
#[derive(GET)]
#[endpoint("/users")]
struct ListUsers {
    page: u32,
    role: String,
}

// a `{param}` takes its field's value and leaves the query
#[derive(GET)]
#[endpoint(GET "/users/{id}/posts")]
struct UserPosts {
    id: u32,
    page: u32,
}

#[test]
fn path_params_fill_the_path() {
    let cmd = UserPosts { id: 7, page: 2 };
    assert_eq!(cmd.url(), "/users/7/posts?page=2");
}

// POST: the fields become the body
#[derive(POST)]
#[endpoint("/users")]
struct CreateUser {
    name: String,
    age: u8,
}

#[test]
fn get_command() {
    let cmd = ListUsers {
        page: 2,
        role: "admin".to_string(),
    };
    println!("{}", cmd.describe());
    assert_eq!(cmd.method(), "GET");
    assert_eq!(cmd.url(), "/users?page=2&role=admin");
    assert_eq!(cmd.body(), None);
}

#[test]
fn post_command() {
    let cmd = CreateUser {
        name: "ada".to_string(),
        age: 36,
    };
    println!("{}", cmd.describe());
    assert_eq!(cmd.method(), "POST");
    assert_eq!(cmd.url(), "/users");
    assert_eq!(cmd.body(), Some("name=ada&age=36".to_string()));
}

struct Found;

// a whole request: base host, fixed pair, headers, renames, optional fields
#[derive(GET)]
#[endpoint(GET "/works/{id}/{path..}?kind=all", host = "https://api.test", reply = Found)]
struct Works<'a> {
    id: &'a str,
    path: &'a str,
    #[serde(rename = "query.title")]
    title: Option<&'a str>,
    r#type: Vec<&'a str>,
    #[header("User-Agent")]
    agent: &'a str,
    #[header("X-Token")]
    token: Option<&'a str>,
}

#[test]
fn every_part_is_encoded_for_its_place() {
    let cmd = Works {
        id: "a/b c%",
        path: "10.1/x<y>#?z",
        title: Some("a&b=c d+é"),
        r#type: vec!["x", "y z"],
        agent: "me (a@b)",
        token: None,
    };
    assert_eq!(
        cmd.url(),
        "https://api.test/works/a%2Fb%20c%25/10.1/x%3Cy%3E%23%3Fz?kind=all\
         &query.title=a%26b%3Dc+d%2B%C3%A9&type=x&type=y+z"
    );
    assert_eq!(cmd.headers(), [("User-Agent", "me (a@b)".to_string())]);
    let _: <Works as ApiCommand>::Reply = Found;
}

#[test]
fn what_is_absent_has_no_pair() {
    let cmd = Works {
        id: "a",
        path: "b",
        title: None,
        r#type: vec![],
        agent: "",
        token: Some("t"),
    };
    assert_eq!(cmd.url(), "https://api.test/works/a/b?kind=all");
    assert_eq!(cmd.headers()[1], ("X-Token", "t".to_string()));
}

// a reply whose fields are asked for by name; serde isn't here to name them
#[derive(Fields)]
#[allow(dead_code)]
struct Paper {
    r#type: u8,
}

#[test]
fn fields_are_listed_by_name() {
    assert_eq!(Paper::FIELDS, ["type"]);
}

#[derive(Fields)]
#[allow(dead_code)]
struct Author {
    name: u8,
    orcid: u8,
}

#[derive(Fields)]
#[allow(dead_code)]
struct Work {
    title: u8,
    #[nested]
    #[serde(rename = "by")]
    authors: Vec<Option<Author>>,
}

#[test]
fn nested_fields_are_listed_by_their_path() {
    assert_eq!(Work::FIELDS, ["title", "by"]);
    assert_eq!(Work::paths(), ["title", "by.name", "by.orcid"]);
}
