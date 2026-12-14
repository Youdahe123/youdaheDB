use std::io::{self, BufRead};
use youdaheDB::graph::{Dir, GraphError};
use youdaheDB::json::{self, Limits, Value};
use youdaheDB::Engine;

const DATA_DIR: &str = "data";
const GRAPH_COMMANDS: [&str; 7] = ["use", "node", "edge", "out", "in", "rmnode", "rmedge"];

fn main() -> io::Result<()> {
    // open replays the wal and loads existing sstables
    let db = Engine::open(DATA_DIR)?;

    println!("youdaheDB v0.1");
    println!(
        "commands: put <key> <value> | get <key> | delete <key> | scan | flush | compact | quit"
    );
    println!(
        "graph:    use <graph> | node <id> (show) | node <id> <json> (write) | edge <src> <label> <dst> [json] | out <id> [label] | in <id> [label] | rmnode <id> | rmedge <src> <label> <dst>"
    );
    println!();
    let mut graph = String::from("default");

    let stdin = io::stdin();
    loop {
        eprint!("db> ");
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break; // stdin closed
        }
        let line = line.trim();

        if line.is_empty() {
            continue;
        }

        let parts: Vec<&str> = line.splitn(3, ' ').collect();
        // graph commands split on any whitespace (see `args`)
        let word = line.split_whitespace().next().unwrap_or("");
        let word = if GRAPH_COMMANDS.contains(&word) {
            word
        } else {
            parts[0]
        };

        match word {
            "put" => {
                if parts.len() < 3 {
                    println!("usage: put <key> <value>");
                    continue;
                }
                db.put(parts[1], parts[2])?;
                println!("OK");
            }

            "get" => {
                if parts.len() < 2 {
                    println!("usage: get <key>");
                    continue;
                }
                match db.get(parts[1])? {
                    Some(value) => println!("{}", value),
                    None => println!("(not found)"),
                }
            }

            "delete" => {
                if parts.len() < 2 {
                    println!("usage: delete <key>");
                    continue;
                }
                db.delete(parts[1])?;
                println!("OK");
            }

            "scan" => {
                let mut count = 0;
                let scan = db.scan()?;
                for entry in scan.iter()? {
                    let (key, value) = entry?;
                    println!("  {} = {}", key, value);
                    count += 1;
                }
                if count == 0 {
                    println!("(empty)");
                }
            }

            "flush" => {
                db.flush()?;
                println!("OK · {} sstable(s)", db.sstable_count()?);
            }

            "compact" => {
                db.compact()?;
                println!("OK · {} sstable(s)", db.sstable_count()?);
            }

            w if GRAPH_COMMANDS.contains(&w) => match graph_command(&db, &mut graph, line) {
                Ok(()) => {}
                Err(GraphError::Io(e)) => return Err(e),
                Err(e) => println!("error: {e}"),
            },

            "quit" | "exit" => {
                println!("bye");
                break;
            }

            _ => {
                println!("unknown command: {}", parts[0]);
            }
        }
    }

    Ok(())
}

// Splits a command into its word and `n` arguments, and whatever follows
// them, kept whole: a JSON object can hold spaces.
fn args(line: &str, n: usize) -> (Vec<&str>, Option<&str>) {
    let mut words = Vec::new();
    let mut rest = line.trim_start();
    while words.len() <= n && !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        words.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    (words, (!rest.is_empty()).then_some(rest))
}

fn props(text: Option<&str>) -> Result<Value, GraphError> {
    match text {
        None => Ok(Value::Object(Vec::new())),
        Some(t) => json::parse(t, Limits::default())
            .map_err(|e| GraphError::Invalid(format!("properties: {e}"))),
    }
}

fn graph_command(db: &Engine, graph: &mut String, line: &str) -> Result<(), GraphError> {
    let usage = |u: &str| Err(GraphError::Invalid(format!("usage: {u}")));
    let (w, rest) = args(line, 3);
    match w[0] {
        "use" if w.len() == 2 && rest.is_none() => {
            youdaheDB::graph::check_graph(w[1])?;
            *graph = w[1].to_string();
            println!("using graph {graph}");
        }
        "use" => return usage("use <graph>"),
        "node" => {
            let (w, rest) = args(line, 1);
            if w.len() != 2 {
                return usage("node <id> to show it, node <id> <json> to write it");
            }
            match rest {
                Some(_) => {
                    db.graph_add_node(graph, w[1], &props(rest)?)?;
                    println!("OK");
                }
                None => match db.graph_node(graph, w[1])? {
                    Some(p) => println!("{}", p.to_json()),
                    None => println!("(not found)"),
                },
            }
        }
        "edge" if w.len() == 4 => {
            db.graph_add_edge(graph, w[1], w[2], w[3], &props(rest)?)?;
            println!("OK");
        }
        "edge" => return usage("edge <src> <label> <dst> [json]"),
        "out" | "in" if (2..=3).contains(&w.len()) && rest.is_none() => {
            let dir = if w[0] == "out" { Dir::Out } else { Dir::In };
            let mut count = 0;
            for n in db.graph_neighbours(graph, w[1], dir, w.get(2).copied())? {
                let n = n?;
                match &n.props {
                    // ids can hold control characters: escape them
                    Some(p) => println!("  -{}-> {} {}", n.label, n.id.escape_debug(), p.to_json()),
                    None => println!("  <-{}- {}", n.label, n.id.escape_debug()),
                }
                count += 1;
            }
            if count == 0 {
                println!("(none)");
            }
        }
        "out" | "in" => return usage("out|in <id> [label]"),
        "rmnode" if w.len() == 2 && rest.is_none() => {
            let gone = db.graph_remove_node(graph, w[1])?;
            println!("{}", if gone { "OK" } else { "(not found)" });
        }
        "rmnode" => return usage("rmnode <id>"),
        "rmedge" if w.len() == 4 && rest.is_none() => {
            let gone = db.graph_remove_edge(graph, w[1], w[2], w[3])?;
            println!("{}", if gone { "OK" } else { "(not found)" });
        }
        "rmedge" => return usage("rmedge <src> <label> <dst>"),
        _ => unreachable!("only graph commands are routed here"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::args;

    #[test]
    fn json_after_the_arguments_stays_whole() {
        let (w, rest) = args(r#"edge a  L b {"x": 1, "y": "two words"}"#, 3);
        assert_eq!(w, ["edge", "a", "L", "b"]);
        assert_eq!(rest, Some(r#"{"x": 1, "y": "two words"}"#));
        let (w, rest) = args("out a", 3);
        assert_eq!(w, ["out", "a"]);
        assert_eq!(rest, None);
    }
}
