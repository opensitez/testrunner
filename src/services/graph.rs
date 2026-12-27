//! The coordinator owns live services. A job slot covers hashing, building
//! and service startup, never the remainder of a ready service's lifetime.
use super::{
    cache::{self, Product},
    *,
};
use std::collections::{BTreeMap, BTreeSet};

fn execute(
    config: &Project,
    results: &Path,
    name: &str,
    deps: Vec<Product>,
    stop: &AtomicBool,
) -> Result<(Product, Option<Running>)> {
    let rule = &config.rules[name];
    let inputs = cache::sources(rule)?;
    let key = cache::key(config, rule, &inputs, &deps)?;
    let mut inherited: Vec<_> = deps.into_iter().flat_map(|p| p.files).collect();
    cache::unique(&mut inherited);
    if !rule.has_action() {
        let mut files = inputs;
        files.extend(inherited);
        cache::unique(&mut files);
        return Ok((
            Product {
                files,
                stamp: key.ok().map(cache::digest).transpose()?,
            },
            None,
        ));
    }
    let argv = rule
        .command
        .as_ref()
        .map(|cmd| cache::expand(cmd, &inputs, &rule.outputs, &inherited))
        .transpose()?
        .unwrap_or_default();
    let mut product = Product {
        files: rule.outputs.clone(),
        stamp: None,
    };
    let path = results.join(".rules").join(format!("{name}.stamp"));
    let old = cache::Record::read(&path);
    let label = if rule.generated {
        format!("{name} ({})", inputs[0].display())
    } else {
        name.to_string()
    };
    let reason = match (&key, &old) {
        (Err(reason), _) => reason.to_string(),
        _ if config.rebuild => "forced by --rebuild".to_string(),
        (_, None) => "no saved result".to_string(),
        (Ok(key), Some(record)) => match record.reusable(key)? {
            Ok(stamp) => {
                eprintln!("[testrunner] rule {label} up to date");
                if config.explain {
                    eprintln!("[testrunner] {label}: inputs, dependencies and outputs match");
                }
                product.stamp = Some(stamp);
                return Ok((product, None));
            }
            Err(reason) => reason,
        },
    };
    if config.explain {
        eprintln!("[testrunner] {label}: {reason}");
    }
    let record = cache::Record::prepare(old.as_ref(), rule, key.ok())?;
    ensure!(!stop.load(Ordering::Acquire), "cancelled");
    // Invalidate before a command can touch the previous outputs, including
    // forced rebuilds that fail without changing a single byte.
    if rule.action.is_none() && path.try_exists()? {
        fs::remove_file(&path)?;
    }
    for output in &rule.outputs {
        if let Some(dir) = output.parent() {
            fs::create_dir_all(dir)?;
        }
    }
    eprintln!("[testrunner] rule {label}");
    let service = if let Some(action) = rule.action {
        actions::perform(action, &inputs, &rule.outputs[0])?;
        None
    } else if let Some(mut spec) = rule.service(name) {
        fs::create_dir_all(results)?;
        spec.command = argv;
        Some(launch(config, &spec, results, stop)?)
    } else {
        let timeout = Duration::from_secs(rule.timeout.or(config.timeout).unwrap_or(60));
        hook(config, &argv, timeout, stop)?;
        None
    };
    for path in &rule.outputs {
        ensure!(path.try_exists()?, "missing output {}", path.display());
    }
    if !rule.is_service() {
        product.stamp = record.finish(&path, rule)?;
    }
    Ok((product, service))
}

pub(super) fn run(
    config: &Project,
    results: &Path,
    names: &[&str],
    services: &mut Services,
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let jobs = config
        .rule_jobs
        .unwrap_or_else(crate::concurrency::default_jobs);
    let indexes: BTreeMap<_, _> = names
        .iter()
        .copied()
        .enumerate()
        .map(|(i, n)| (n, i))
        .collect();
    let mut waiting = vec![0; names.len()];
    let mut children = vec![vec![]; names.len()];
    let mut ready = BTreeSet::new();
    let mut products = vec![None::<Product>; names.len()];
    for (i, &name) in names.iter().enumerate() {
        for dep in &config.rules[name].deps {
            children[indexes[dep.as_str()]].push(i);
            waiting[i] += 1;
        }
        if waiting[i] == 0 {
            ready.insert(i);
        }
    }
    let stop = &AtomicBool::new(false);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let mut active = 0;
        let result = (|| {
            while active > 0 || !ready.is_empty() {
                services.check()?;
                while active < jobs
                    && let Some(i) = ready.pop_first()
                {
                    let name = names[i];
                    let deps = config.rules[name]
                        .deps
                        .iter()
                        .map(|d| products[indexes[d.as_str()]].clone().unwrap())
                        .collect();
                    let tx = tx.clone();
                    thread::Builder::new().spawn_scoped(scope, move || {
                        let result =
                            std::panic::catch_unwind(|| execute(config, results, name, deps, stop))
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("rule thread panicked")))
                                .with_context(|| format!("rule {name} failed"));
                        let _ = tx.send((i, result));
                    })?;
                    active += 1;
                }
                let (i, done) = match rx.recv_timeout(POLL) {
                    Ok(item) => item,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(e) => return Err(e.into()),
                };
                active -= 1;
                let (product, service) = done?;
                if let Some(s) = service {
                    services.0.push(s);
                }
                products[i] = Some(product);
                for &child in &children[i] {
                    waiting[child] -= 1;
                    if waiting[child] == 0 {
                        ready.insert(child);
                    }
                }
            }
            services.check()
        })();
        stop.store(true, Ordering::Release);
        result
    })
}
