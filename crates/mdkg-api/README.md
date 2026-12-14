# The mdkg Rust library

`mdkg-api` is the in-process interface to the mdkg kernel. A linked Rust
program calls the same operation registry as the CLI, MCP, and `mdkg serve`.

## Add the dependency

Add this to your application's `Cargo.toml` to use the 0.7.10 API shown here.

```toml
[dependencies]
mdkg-api = "=0.7.10"
```

`mdkg-api` is published on crates.io. Its Rust API has no stability guarantee
in 0.7.x. The crate is pre-1.0, and a minor release may break the API. Pin the
release you have tested and review updates before lifting the pin.

## List the nodes in a graph

Keep a `Kernel` in your application and open each `Graph` by its exact root.
The example creates a temporary graph, opens it read-only, and calls
`node.list` from the current process. An empty JSON object requests the
default list. The operation returns a `Report` with data on success and
diagnostics that can explain warnings or a refusal.

```rust
use std::{error::Error, fs, path::Path};

use mdkg_api::{Caller, Kernel, OpenOptions, Options, Request};

fn list_nodes(root: &Path) -> Result<(), Box<dyn Error>> {
    let kernel = Kernel::new(Options::default());
    let graph = kernel.open(root, OpenOptions::default().read_only(true))?;
    let call = graph.call(Caller::this_process())?;
    let request = Request {
        op: "node.list",
        body: "{}".parse()?,
    };
    let report = call.run(request.op, &request);
    let data = report
        .data
        .ok_or_else(|| format!("node.list failed: {:?}", report.diagnostics))?;
    let nodes = data["nodes"].as_array().ok_or("missing nodes array")?;
    println!("Found {} nodes.", nodes.len());
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("mdkg-api-example-{}", std::process::id()));
    fs::create_dir(&root)?;
    let result = (|| {
        fs::create_dir(root.join(".mdkg"))?;
        fs::write(root.join(".mdkg/config.json"), "{}\n")?;
        list_nodes(&root)
    })();
    fs::remove_dir_all(&root)?;
    result
}
```

The program prints `Found 0 nodes.` It uses no network and removes its
temporary graph when the call returns. For an existing checkout-mode graph,
pass its root to `list_nodes` and skip the temporary graph setup.

In the mdkg workspace, run `cargo test -p mdkg-api --doc` to compile and run
this example as a doctest.
