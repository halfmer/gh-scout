use gh_scout::{OfflineExpander, QueryExpander, SearchRequest};

#[tokio::main]
async fn main() {
    let expander = OfflineExpander::default();
    for query in std::env::args().skip(1) {
        let expansion = expander.expand(&SearchRequest::new(&query)).await.unwrap();
        println!(
            "{query} => {} | {:?}",
            expansion
                .intent
                .concepts
                .iter()
                .map(|c| c.term.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            expansion.intent.languages
        );
        for q in expansion.queries {
            println!("  {} [{}] {}", q.id, q.strategy, q.query);
        }
        for warning in expansion.warnings {
            eprintln!("{warning}");
        }
    }
}
