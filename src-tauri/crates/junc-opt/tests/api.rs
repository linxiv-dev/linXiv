// tests/api.rs
use junc_opt::{GET, POST};

// The trait the derives implement. It has to be defined here (or in a normal
// library crate), because a proc-macro crate can only export macros.
trait ApiCommand {
    fn method(&self) -> &'static str;
    fn url(&self) -> String;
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
