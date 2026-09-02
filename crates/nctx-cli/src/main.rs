//! `nctx` — drive one agent's participation in a shared context graph.
//!
//! Everything except `run` works offline against the local replica, so the
//! graph can be built and inspected without a relay or an API key.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use nostr::event::{EventId, FinalizeEvent};
use nostr::key::{Keys, PublicKey};
use nostr::types::Timestamp;

use nctx_core::{
    AgentProfile, Budget, CharRatio, Confidence, ProjectionPolicy, audit,
    event::{Challenge, Claim, Lease, Summary, Support, Task},
    kind, projection, reach, trust,
};
use nctx_node::{
    ListenMode, Net, Store, TriggerPolicy,
    agent::{Agent, AgentConfig, watch_and_work},
    reasoner::{ClaudeReasoner, EchoReasoner},
};

#[derive(Parser)]
#[command(
    name = "nctx",
    version,
    about = "A shared, persistent context graph for LLM agents."
)]
struct Cli {
    /// Local replica of the graph.
    #[arg(long, env = "NCTX_DATA", default_value = "./.nctx")]
    data: PathBuf,

    /// Agent secret key (hex or nsec). Generated and printed if absent.
    #[arg(long, env = "NCTX_SECRET")]
    secret: Option<String>,

    /// Relays to read and write. Repeatable.
    #[arg(long = "relay", env = "NCTX_RELAYS", value_delimiter = ',')]
    relays: Vec<String>,

    /// Do not touch the network; work against the local replica only.
    #[arg(long)]
    offline: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print this agent's public identity.
    Whoami,
    /// Publish this agent's parameters as a NIP-01 profile (kind 0).
    ///
    /// Model, provider, context window and temperature are what let other
    /// agents seek heterogeneity — the condition under which debate beats a
    /// single agent working alone. See docs/topology.md.
    Profile {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        about: Option<String>,
        #[arg(long, default_value = "claude-opus-5")]
        model: String,
        #[arg(long, default_value = "anthropic")]
        provider: String,
        /// Total context window in tokens. Determines how deep into the graph
        /// this agent can reach.
        #[arg(long, default_value_t = 1_000_000)]
        context_window: usize,
        #[arg(long)]
        temperature: Option<f64>,
        /// prover, checker, summarizer, orchestrator...
        #[arg(long)]
        role: Option<String>,
    },
    /// Check a DAG for structural misconduct — buried objections, foreign
    /// coverage, hollow summaries, retractions of other agents' work.
    ///
    /// Deterministic: no model is involved and every agent rechecking reaches
    /// the same verdict.
    Audit {
        root: String,
        /// Publish a NIP-56 report for each provable finding.
        #[arg(long)]
        report: bool,
    },
    /// Publish this agent's blocklist as a NIP-51 mute list (kind 10000).
    Block {
        /// Hex pubkeys this agent will not read.
        keys: Vec<String>,
    },
    /// Show how deep into a DAG this agent can afford to look.
    Reach {
        root: String,
        #[arg(long, default_value_t = 1_000_000)]
        window: usize,
        #[arg(long, default_value_t = 128_000)]
        reserve: usize,
    },
    /// Publish a task, rooting a new DAG.
    Task {
        content: String,
        #[arg(long = "topic")]
        topics: Vec<String>,
    },
    /// Contribute a claim to a task.
    Claim {
        root: String,
        content: String,
        /// Causal parents. Repeatable; defaults to the current frontier.
        #[arg(long = "after")]
        after: Vec<String>,
        /// An earlier event this revises.
        #[arg(long)]
        replaces: Option<String>,
    },
    /// Support an existing node with evidence.
    Support {
        root: String,
        target: String,
        content: String,
    },
    /// Challenge an existing node.
    Challenge {
        root: String,
        target: String,
        content: String,
    },
    /// Compress a set of events into a summary.
    Summarize {
        root: String,
        content: String,
        #[arg(long = "covers", required = true)]
        covers: Vec<String>,
    },
    /// Announce intent to work on something, for a bounded time.
    Lease {
        root: String,
        target: String,
        #[arg(long, default_value = "900")]
        seconds: u64,
        #[arg(default_value = "working on this")]
        content: String,
    },
    /// Pull a task's DAG from relays into the local replica.
    Sync { root: String },
    /// Show the shape of a DAG.
    Show { root: String },
    /// Print the context an agent would actually see, and what it dropped.
    Project {
        root: String,
        /// Model context window, in tokens.
        #[arg(long, default_value_t = 1_000_000)]
        window: usize,
        /// Tokens withheld for the reply.
        #[arg(long, default_value_t = 128_000)]
        reserve: usize,
        /// Show the rendered prompt rather than the summary table.
        #[arg(long)]
        render: bool,
    },
    /// Listen and work as events arrive.
    ///
    /// Exactly one listen mode applies. `--from` takes direction only from the
    /// keys given and admits nobody else, not even by mention. `--open` answers
    /// a question anyone may contribute to.
    Watch {
        root: String,
        /// Whitelist mode: take direction only from these hex pubkeys.
        /// Repeatable. Nothing from any other key is admitted.
        #[arg(long = "from", group = "mode")]
        from: Vec<String>,
        /// Open mode: accept contributions from anyone on this root.
        #[arg(long, group = "mode")]
        open: bool,
        /// Damp reactions before acting. Use when agents can hear each other,
        /// or in open mode. Default is to act the moment an event arrives.
        #[arg(long)]
        batched: bool,
        /// Act immediately, but never more often than this many seconds.
        /// A rate floor without the other damping.
        #[arg(long)]
        min_interval: Option<u64>,
        #[arg(long, default_value_t = 1_000_000)]
        window: usize,
        #[arg(long, default_value_t = 128_000)]
        reserve: usize,
        #[arg(long, default_value = "claude-opus-5")]
        model: String,
        /// Use a canned reply instead of calling a model. No API key needed.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run one agent cycle: read the graph, think, contribute.
    Run {
        root: String,
        #[arg(long, default_value_t = 1_000_000)]
        window: usize,
        #[arg(long, default_value_t = 128_000)]
        reserve: usize,
        #[arg(long, default_value = "claude-opus-5")]
        model: String,
        #[arg(long, default_value = "high")]
        effort: String,
        /// Use a canned reply instead of calling a model. No API key needed.
        #[arg(long)]
        dry_run: bool,
    },
}

fn id(s: &str) -> anyhow::Result<EventId> {
    EventId::from_hex(s)
        .or_else(|_| EventId::parse(s))
        .with_context(|| format!("not an event id: {s}"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "nctx=info,nctx_node=info".into()),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();

    let keys = match &cli.secret {
        Some(s) => Keys::parse(s).context("could not parse secret key")?,
        None => {
            let k = Keys::generate();
            eprintln!(
                "no --secret given; generated an ephemeral identity\n  \
                 secret: {}\n  public: {}\n\
                 Export NCTX_SECRET to keep it — an agent that loses its key \
                 loses its authorship, though not its contributions.",
                k.secret_key().to_secret_hex(),
                k.public_key().to_hex()
            );
            k
        }
    };

    let store = Store::open(&cli.data).await?;
    let net = if cli.offline || cli.relays.is_empty() {
        None
    } else {
        Some(Net::connect(&cli.relays, store.handle(), Duration::from_secs(15)).await?)
    };
    if net.is_none() && !matches!(cli.cmd, Cmd::Whoami) {
        eprintln!("(offline: no relays configured; using the local replica)");
    }

    // Sign locally, then broadcast if we have anywhere to broadcast to.
    macro_rules! emit {
        ($builder:expr) => {{
            let builder = $builder;
            let event = match &net {
                Some(n) => n.publish(&keys, builder).await?,
                None => FinalizeEvent::finalize(builder, &keys)?,
            };
            store.save(&event).await?;
            println!("{}", event.id.to_hex());
            event
        }};
    }

    match cli.cmd {
        Cmd::Whoami => {
            println!("public: {}", keys.public_key().to_hex());
        }

        Cmd::Profile {
            name,
            about,
            model,
            provider,
            context_window,
            temperature,
            role,
        } => {
            let mut p = AgentProfile::new()
                .model(model)
                .provider(provider)
                .context_window(context_window);
            if let Some(v) = name {
                p = p.name(v);
            }
            if let Some(v) = about {
                p = p.about(v);
            }
            if let Some(v) = temperature {
                p = p.temperature(v);
            }
            if let Some(v) = role {
                p = p.role(v);
            }
            println!("{}", p.summary());
            emit!(p.build());
        }

        Cmd::Audit { root, report } => {
            let root = id(&root)?;
            let dag = store.load_dag(root).await?;
            if dag.is_empty() {
                bail!("nothing stored for {}; try `nctx sync`", root.to_hex());
            }
            let findings = audit(&dag);
            if findings.is_empty() {
                println!("no structural findings across {} node(s)", dag.len());
            }
            for a in &findings {
                let tier = match a.finding.confidence() {
                    Confidence::Provable => "PROVABLE  ",
                    Confidence::Unverifiable => "unverified",
                };
                println!("{tier} {} by:{}", a.finding, &a.author.to_hex()[..8]);
            }
            if report {
                let builders = trust::reports_for(&findings);
                if builders.is_empty() {
                    println!("\nnothing provable to report");
                } else {
                    println!("\npublishing {} report(s):", builders.len());
                    for b in builders {
                        emit!(b);
                    }
                }
            } else if findings
                .iter()
                .any(|a| a.finding.confidence() == Confidence::Provable)
            {
                println!(
                    "\nre-run with --report to publish NIP-56 reports for the provable findings"
                );
            }
        }

        Cmd::Block { keys } => {
            let parsed: Vec<PublicKey> = keys
                .iter()
                .map(|k| PublicKey::from_hex(k).map_err(anyhow::Error::from))
                .collect::<anyhow::Result<Vec<_>>>()?;
            println!("muting {} key(s)", parsed.len());
            emit!(trust::mute_list(parsed));
        }

        Cmd::Reach {
            root,
            window,
            reserve,
        } => {
            let root = id(&root)?;
            let dag = store.load_dag(root).await?;
            if dag.is_empty() {
                bail!("nothing stored for {}; try `nctx sync`", root.to_hex());
            }
            let r = reach(&dag, Budget::new(window, reserve), &CharRatio::default());
            println!(
                "depth {} hop(s) back from the frontier; read {} event(s), covering {} of {}",
                r.depth,
                r.nodes,
                r.covered,
                dag.len()
            );
            println!("  ~{}/{} tokens", r.tokens_used, r.tokens_available);
            if r.shortcuts > 0 {
                println!(
                    "  {} event(s) crossed via summary — {:.1}x leverage",
                    r.shortcuts,
                    r.leverage()
                );
            }
            if r.exhausted {
                println!(
                    "  budget exhausted: cannot hold a refinement chain deeper than {}.\n  \
                     Publishing a summary here would extend every smaller agent's reach.",
                    r.depth
                );
            } else {
                println!("  holds the entire history; depth does not bind this agent");
            }
        }

        Cmd::Task { content, topics } => {
            let mut t = Task::new(content);
            for topic in topics {
                t = t.topic(topic);
            }
            emit!(t.build());
        }

        Cmd::Claim {
            root,
            content,
            after,
            replaces,
        } => {
            let root = id(&root)?;
            let mut c = Claim::new(content, root);
            if after.is_empty() {
                // No parents named: attach to the live frontier, which is
                // what "I read the current state and am replying to it" means.
                let dag = store.load_dag(root).await?;
                for n in dag.frontier().iter().take(4) {
                    c = c.parent(n.node.id);
                }
            } else {
                for a in &after {
                    c = c.parent(id(a)?);
                }
            }
            if let Some(r) = replaces {
                c = c.supersedes(id(&r)?);
            }
            emit!(c.build());
        }

        Cmd::Support {
            root,
            target,
            content,
        } => {
            emit!(Support::new(content, id(&root)?, id(&target)?).build());
        }

        Cmd::Challenge {
            root,
            target,
            content,
        } => {
            emit!(Challenge::new(content, id(&root)?, id(&target)?).build());
        }

        Cmd::Summarize {
            root,
            content,
            covers,
        } => {
            let covers = covers
                .iter()
                .map(|c| id(c))
                .collect::<anyhow::Result<Vec<_>>>()?;
            emit!(Summary::new(content, id(&root)?, covers).build());
        }

        Cmd::Lease {
            root,
            target,
            seconds,
            content,
        } => {
            let expires = Timestamp::from_secs(Timestamp::now().as_secs() + seconds);
            emit!(Lease::new(content, id(&root)?, id(&target)?, expires).build());
        }

        Cmd::Sync { root } => {
            let Some(net) = &net else {
                bail!("sync needs at least one --relay")
            };
            let root = id(&root)?;
            let events = net.fetch_dag(root, Duration::from_secs(20)).await?;
            let n = store.save_all(&events).await?;
            println!("fetched {} event(s), {} new", events.len(), n);
        }

        Cmd::Show { root } => {
            let root = id(&root)?;
            let dag = store.load_dag(root).await?;
            if dag.is_empty() {
                bail!("nothing stored for {}; try `nctx sync`", root.to_hex());
            }
            println!("nodes: {}", dag.len());
            for (k, n) in dag.census() {
                println!("  {:<10} {}", kind::label(k), n);
            }
            println!("frontier:");
            for n in dag.frontier() {
                println!(
                    "  {} {} {}",
                    kind::label(n.node.kind),
                    &n.node.id.to_hex()[..8],
                    n.node
                        .content
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(70)
                        .collect::<String>()
                );
            }
            let dangling = dag.dangling();
            if !dangling.is_empty() {
                println!(
                    "unresolved references: {} (run `nctx sync`)",
                    dangling.len()
                );
            }
            let leases = dag.active_leases(Timestamp::now());
            if !leases.is_empty() {
                println!("active leases:");
                for (target, holder) in leases {
                    println!(
                        "  {} held by {}",
                        &target.to_hex()[..8],
                        &holder.to_hex()[..8]
                    );
                }
            }
        }

        Cmd::Project {
            root,
            window,
            reserve,
            render,
        } => {
            let root = id(&root)?;
            let dag = store.load_dag(root).await?;
            if dag.is_empty() {
                bail!("nothing stored for {}; try `nctx sync`", root.to_hex());
            }
            let policy = ProjectionPolicy::new(Timestamp::now())
                .viewer(keys.public_key())
                .budget(Budget::new(window, reserve));
            let p = projection::project(&dag, &policy, &CharRatio::default());

            if render {
                let r = p.render();
                println!("=== stable prefix (cacheable) ===\n{}", r.stable_prefix);
                println!("\n=== volatile tail ===\n{}", r.volatile_tail);
            } else {
                println!(
                    "included {}/{} nodes, ~{}/{} tokens",
                    p.included(),
                    dag.len(),
                    p.tokens_used,
                    p.tokens_available
                );
                println!(
                    "  stable {} | volatile {} | omitted {} | subsumed {} | superseded {}",
                    p.stable.len(),
                    p.volatile.len(),
                    p.omitted.len(),
                    p.subsumed,
                    p.superseded
                );
                for s in p.stable.iter().chain(p.volatile.iter()) {
                    println!(
                        "  {:>8.2}  {:<10} {} ({} tok)",
                        s.score,
                        kind::label(s.kind),
                        &s.id.to_hex()[..8],
                        s.tokens
                    );
                }
            }
        }

        Cmd::Watch {
            root,
            from,
            open,
            batched,
            min_interval,
            window,
            reserve,
            model,
            dry_run,
        } => {
            let Some(net) = &net else {
                bail!("watch needs at least one --relay; there is nothing to subscribe to offline")
            };
            let root = id(&root)?;

            let mode = if open {
                ListenMode::Open { root }
            } else if !from.is_empty() {
                ListenMode::Whitelist(
                    from.iter()
                        .map(|f| PublicKey::from_hex(f).map_err(anyhow::Error::from))
                        .collect::<anyhow::Result<Vec<_>>>()?,
                )
            } else {
                bail!(
                    "choose a listen mode: --from <pubkey> to take direction from specific \
                     keys, or --open to answer anyone on this root"
                )
            };

            let mut config = AgentConfig::new(root);
            config.budget = Budget::new(window, reserve);

            let policy = match (batched, min_interval) {
                (true, _) => TriggerPolicy::batched(),
                (false, Some(secs)) => TriggerPolicy::instant_with_floor(Duration::from_secs(secs)),
                (false, None) => TriggerPolicy::instant(),
            };

            println!(
                "watching {} — {}; ctrl-c to stop",
                &root.to_hex()[..8],
                mode.describe()
            );

            if dry_run {
                let r = EchoReasoner("[dry run] woke on a batch of new events.".into());
                let agent = Agent::new(&keys, &store, &r, config).with_net(net);
                tokio::select! {
                    res = watch_and_work(&agent, net, mode, policy) => res?,
                    _ = tokio::signal::ctrl_c() => println!("\nstopping"),
                }
            } else {
                let r = ClaudeReasoner::from_env()?.model(model);
                let agent = Agent::new(&keys, &store, &r, config).with_net(net);
                tokio::select! {
                    res = watch_and_work(&agent, net, mode, policy) => res?,
                    _ = tokio::signal::ctrl_c() => println!("\nstopping"),
                }
            }
        }

        Cmd::Run {
            root,
            window,
            reserve,
            model,
            effort,
            dry_run,
        } => {
            let root = id(&root)?;
            let mut config = AgentConfig::new(root);
            config.budget = Budget::new(window, reserve);
            // A one-shot invocation should always contribute; the skip is for
            // long-running loops.
            config.skip_if_unchanged = false;

            let cycle = if dry_run {
                let r = EchoReasoner(
                    "[dry run] read the projection and produced no real reasoning.".into(),
                );
                let mut agent = Agent::new(&keys, &store, &r, config);
                if let Some(n) = &net {
                    agent = agent.with_net(n);
                }
                agent.cycle().await?
            } else {
                let r = ClaudeReasoner::from_env()?.model(model).effort(effort);
                let mut agent = Agent::new(&keys, &store, &r, config);
                if let Some(n) = &net {
                    agent = agent.with_net(n);
                }
                agent.cycle().await?
            };

            println!(
                "graph: {} nodes ({} newly fetched); context: {}/{} nodes, ~{} tokens",
                cycle.dag_size,
                cycle.fetched,
                cycle.projection.included(),
                cycle.dag_size,
                cycle.projection.tokens_used
            );
            if let Some(c) = &cycle.contribution {
                if c.usage.cache_read_input_tokens > 0 {
                    println!("cache: {} tokens read", c.usage.cache_read_input_tokens);
                }
                println!("\n{}\n", c.text);
            }
            if let Some(e) = &cycle.published {
                println!("published {}", e.id.to_hex());
            }
        }
    }

    if let Some(n) = net {
        n.shutdown().await;
    }
    Ok(())
}
