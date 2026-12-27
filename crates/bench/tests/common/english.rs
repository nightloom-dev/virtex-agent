/// A-47: то, что пишет `lazarus-bench`, читают судьи, — кириллицы там нет.
pub fn english(what: &str, text: &str) {
    let cyrillic = text.lines().find(|l| l.chars().any(|c| ('\u{400}'..='\u{4ff}').contains(&c)));
    assert_eq!(cyrillic, None, "не по-английски: {what}");
}
