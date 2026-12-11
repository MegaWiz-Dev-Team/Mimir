// The start-up log line "Connecting to database" must say where the API connects without the
// password. These are integration tests because the crate's lib test target does not build on its own.

use mimir_core_ai::services::db::redacted_database_url;

#[test]
fn hides_the_password_and_keeps_where_it_connects() {
    let shown = redacted_database_url("mysql://app:s3cr3t-Pa55@db.example.svc:3306/appdb");
    assert!(!shown.contains("s3cr3t-Pa55"), "password still in {shown}");
    assert_eq!(shown, "mysql://app:***@db.example.svc:3306/appdb");
}

#[test]
fn hides_a_percent_encoded_password() {
    let shown = redacted_database_url("mysql://app:p%40ss%3Aw0rd@db:3306/appdb");
    assert!(!shown.contains("p%40ss"), "password still in {shown}");
    assert!(!shown.contains("w0rd"), "password still in {shown}");
    assert_eq!(shown, "mysql://app:***@db:3306/appdb");
}

#[test]
fn leaves_a_url_without_a_password_as_it_is() {
    assert_eq!(redacted_database_url("mysql://app@db:3306/appdb"), "mysql://app@db:3306/appdb");
}

#[test]
fn does_not_echo_a_url_it_cannot_read() {
    let shown = redacted_database_url("app:s3cr3t-Pa55@db:3306/appdb");
    assert!(!shown.contains("s3cr3t-Pa55"), "password still in {shown}");
}
