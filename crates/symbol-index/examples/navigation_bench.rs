//! Offline comparison against an existing trusted local v4 snapshot.
use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
    time::Instant,
};
use symbol_index::{
    SymbolIndex,
    disk::{DiskDefinitionIndex, Query},
};
fn open(dest: &Path) -> Result<DiskDefinitionIndex, Box<dyn std::error::Error>> {
    let start = Instant::now();
    let (layout, pieces): (symbol_index::disk::Segments, Vec<symbol_index::disk::PieceMetadata>) =
        serde_json::from_reader(BufReader::new(File::open(dest.join("segments.json"))?))?;
    if !symbol_index::disk::verified_pieces(dest, &pieces)? {
        return Err("segment verification failed".into());
    }
    println!(
        "{} bytes verified in {:?}",
        pieces.iter().map(|p| p.bytes).sum::<u64>(),
        start.elapsed()
    );
    Ok(layout.open(dest)?)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<_> = std::env::args().collect();
    let compare = args.get(1).is_some_and(|v| v == "--compare");
    if compare {
        args.remove(1);
    }
    if args.len() < 4 {
        return Err("usage: navigation_bench --segments DIR MANIFEST SHARD_ROOT | --compare SNAPSHOT DIR QUERY... | --read DIR QUERY...".into());
    }
    let dest = Path::new(&args[2]);
    if args[1] == "--segments" || args[1] == "--refresh" {
        #[derive(serde::Deserialize)]
        struct Manifest {
            shards: Vec<symbol_index::ShardMetadata>,
        }
        let m: Manifest = serde_json::from_reader(BufReader::new(File::open(&args[3])?))?;
        let dir = Path::new(args.get(4).ok_or("missing shard root")?);
        let start = Instant::now();
        let (segments, pieces, stats) = if args[1] == "--refresh" {
            let prior = Path::new(args.get(5).ok_or("missing previous directory")?);
            let (old, pieces): (
                symbol_index::disk::Segments,
                Vec<symbol_index::disk::PieceMetadata>,
            ) = serde_json::from_reader(BufReader::new(File::open(prior.join("segments.json"))?))?;
            let new = SymbolIndex::scan_shards(dir)?;
            symbol_index::disk::Segments::build(
                dest,
                dir,
                &new,
                Some((prior, &old, &m.shards, &pieces)),
                || true,
            )?
        } else {
            symbol_index::disk::Segments::build(dest, dir, &m.shards, None, || true)?
        };
        println!("reused {} segments", stats.reused_pieces);
        println!(
            "{} segments, {} bytes, built {:?}",
            pieces.len(),
            stats.new_piece_bytes,
            start.elapsed()
        );
        serde_json::to_writer(File::create(dest.join("segments.json"))?, &(segments, pieces))?;
        return Ok(());
    }
    if args[1] == "--read" {
        let start = Instant::now();
        let disk = open(dest)?;
        println!("open {:?}, {} definitions", start.elapsed(), disk.definition_count());
        for query in &args[3..] {
            let start = Instant::now();
            let (view, count) = disk.search(query, 50, &[])?;
            let (matches, _) = view.search_limited(query, 50, |_| true);
            println!("search {} matches {:?}", count, start.elapsed());
            if let Some(d) = matches.first() {
                let start = Instant::now();
                let mut view = disk.file_view(&d.path)?;
                let sym = view
                    .symbol_at(&d.path, d.range.start_line, d.range.start_col)
                    .ok_or("no occurrence")?
                    .to_owned();
                disk.load_symbol(&mut view, &sym, Query::Declarations)?;
                println!(
                    "{} declarations {:?}",
                    view.definition_sites(&sym).len(),
                    start.elapsed()
                );
                let start = Instant::now();
                disk.load_symbol(&mut view, &sym, Query::References)?;
                println!("{} references {:?}", view.references(&sym).len(), start.elapsed());
                let start = Instant::now();
                disk.load_symbol(&mut view, &sym, Query::Implementations)?;
                println!("{} implementations {:?}", view.implementors(&sym).len(), start.elapsed());
            }
        }
        return Ok(());
    }
    let start = Instant::now();
    let mut reader = BufReader::with_capacity(1024 * 1024, File::open(&args[1])?);
    let mut header = [0; 12];
    reader.read_exact(&mut header)?;
    assert_eq!(&header, b"JABARIDX\x04\0\0\0");
    let index = SymbolIndex::read_snapshot(reader)?;
    println!(
        "loaded {} shards {} defs {} refs {:?}",
        index.shard_count(),
        index.definition_count(),
        index.reference_count(),
        start.elapsed()
    );
    if !compare {
        return Err("use --segments, --compare or --read".into());
    }
    let mut checked = 0;
    let mut references = 0;
    let mut implementations = 0;
    let disk = open(dest)?;
    assert_eq!(disk.definition_count(), index.definition_count());
    for query in &args[3..] {
        let (expected, total) = index.search_limited(query, 50, |_| true);
        let start = Instant::now();
        let (view, count) = disk.search(query, 50, &[])?;
        let (actual, _) = view.search_limited(query, 50, |_| true);
        println!("search {} matches {:?}", count, start.elapsed());
        assert_eq!(total, count);
        for (a, b) in actual.iter().zip(&expected) {
            assert_eq!((&a.symbol, &a.path, a.range), (&b.symbol, &b.path, b.range));
            checked += 1;
            let mut view = disk.file_view(&a.path)?;
            let sym = &a.symbol;
            disk.load_symbol(&mut view, sym, Query::References)?;
            assert!(index.references(sym).zip(view.references(sym)).all(|(a, b)| (
                a.path,
                a.range,
                a.encoding,
                a.is_import
            ) == (
                b.path,
                b.range,
                b.encoding,
                b.is_import
            )));
            assert_eq!(index.references(sym).len(), view.references(sym).len());
            references += view.references(sym).len();
            assert_eq!(
                rmp_serde::to_vec(&index.definition_sites(sym))?,
                rmp_serde::to_vec(&view.definition_sites(sym))?
            );
            disk.load_symbol(&mut view, sym, Query::Implementations)?;
            implementations += view.implementors(sym).len();
            assert_eq!(
                rmp_serde::to_vec(&index.implementors(sym))?,
                rmp_serde::to_vec(&view.implementors(sym))?
            );
            assert_eq!(
                index.symbol_at(&a.path, a.range.start_line, a.range.start_col),
                view.symbol_at(&a.path, a.range.start_line, a.range.start_col)
            );
        }
        assert_eq!(actual.len(), expected.len());
    }
    println!("checked {checked} sites, {references} references, {implementations} implementations");
    Ok(())
}
