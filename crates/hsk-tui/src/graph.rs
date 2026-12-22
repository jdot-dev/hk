//! Deterministic layered geometry, independent of the terminal and application.
use crate::{theme::Theme, widgets};
use hsk_sources::ItemState;
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use std::collections::BTreeMap;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub id: String,
    pub depends: Vec<String>,
    pub state: ItemState,
}
#[derive(Clone, Debug)]
pub(crate) struct Placement {
    pub index: usize,
    pub depth: usize,
    pub x: u16,
    pub y: u16,
    pub top: u16,
    pub height: u16,
    pub width: u16,
}
#[derive(Debug)]
pub(crate) struct Graph {
    pub nodes: Vec<Placement>,
    pub edges: Vec<Vec<(u16, u16)>>,
    pub width: u16,
    pub height: u16,
    pub table: bool,
}
/// Share one trunk per layer gap and route skipped layers through interior row gaps.
pub(crate) fn layout(nodes: &[Node]) -> Graph {
    if nodes.len() > 24 {
        return Graph {
            nodes: vec![],
            edges: vec![],
            width: 0,
            height: nodes.len().min(65534) as u16 + 1,
            table: true,
        };
    }
    let ids: BTreeMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    let depths = depths(nodes);
    let layers = depths.iter().max().copied().unwrap_or(0) + 1;
    let mut widths = vec![4u16; layers];
    let mut counts = vec![0u16; layers];
    for (i, n) in nodes.iter().enumerate() {
        widths[depths[i]] = widths[depths[i]].max((n.id.width().min(24) + 4) as u16);
    }
    // Ignore malformed external references and duplicate edges before allocating
    // geometry; a small graph cannot acquire unbounded height from invalid ports.
    let parents: Vec<Vec<usize>> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let mut seen = std::collections::BTreeSet::new();
            n.depends
                .iter()
                .filter_map(|id| ids.get(id.as_str()).copied())
                .filter(|p| depths[*p] < depths[i] && seen.insert(*p))
                .collect()
        })
        .collect();
    // Multiple parents get separate entry ports on a taller tinted pill. The label
    // remains a single line; no arrow is erased by another edge at a shared endpoint.
    let heights: Vec<u16> = parents.iter().map(|p| p.len().max(1) as u16).collect();
    let band = heights.iter().copied().max().unwrap_or(1);
    let skips = parents
        .iter()
        .enumerate()
        .any(|(i, ps)| ps.iter().any(|p| depths[i] > depths[*p] + 1));
    // Skipped layers need clearance around their horizontal edge channel.
    let stride = band + if skips { 3 } else { 1 };
    let mut starts = vec![0u16; layers];
    for i in 1..layers {
        starts[i] = starts[i - 1] + widths[i - 1] + 7;
    }
    let mut placed = vec![];
    for (i, depth) in depths.iter().copied().enumerate() {
        let top = counts[depth] * stride;
        placed.push(Placement {
            index: i,
            depth,
            x: starts[depth],
            y: top + (heights[i] - 1) / 2,
            top,
            height: heights[i],
            width: widths[depth],
        });
        counts[depth] += 1;
    }
    // A single-row chain with a shortcut still needs an interior channel: move the
    // final layer to row two, instead of drawing a bracket outside the graph.
    if skips && counts.iter().all(|n| *n <= 1) {
        for p in &mut placed {
            if p.depth == layers - 1 {
                p.y += stride;
                p.top += stride;
            }
        }
        counts[layers - 1] = 2;
    }
    let slots = counts.iter().max().copied().unwrap_or(1);
    let height = placed.iter().map(|p| p.top + p.height).max().unwrap_or(1);
    let trunk = |depth: usize| starts[depth] + widths[depth] + 2;
    let mut edges = vec![];
    for (i, ps) in parents.iter().enumerate() {
        for (port, p) in ps.iter().enumerate() {
            let a = &placed[*p];
            let b = &placed[i];
            let end_y = b.top + port as u16;
            let mut points = vec![(a.x + a.width + 1, a.y), (trunk(a.depth), a.y)];
            if b.depth > a.depth + 1 {
                let lane = (a.top / stride).min(slots.saturating_sub(2)) * stride + band + 1;
                points.push((trunk(a.depth), lane));
                // Intermediate gaps use their same shared trunk, never a second line.
                for depth in a.depth + 1..b.depth {
                    points.push((trunk(depth), lane));
                }
            }
            points.extend([(trunk(b.depth - 1), end_y), (b.x - 2, end_y)]);
            edges.push(points);
        }
    }

    Graph {
        nodes: placed,
        edges,
        width: starts[layers - 1] + widths[layers - 1],
        height,
        table: false,
    }
}
/// Dependency depths for a bounded composer draft, including its table preview.
pub(crate) fn depths(nodes: &[Node]) -> Vec<usize> {
    let ids: BTreeMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    let mut depths = vec![None; nodes.len()];
    for _ in 0..nodes.len() {
        let mut changed = false;
        for (i, n) in nodes.iter().enumerate() {
            if depths[i].is_some() {
                continue;
            }
            let parents: Vec<_> = n
                .depends
                .iter()
                .filter_map(|d| ids.get(d.as_str()).copied())
                .collect();
            if parents.iter().all(|p| depths[*p].is_some()) {
                depths[i] = Some(
                    parents
                        .iter()
                        .filter_map(|p| depths[*p])
                        .max()
                        .map_or(0, |d| d + 1),
                );
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // Malformed/cyclic external graphs remain finite and inspectable.
    depths.into_iter().map(|d| d.unwrap_or(0)).collect()
}
fn edge_cells(graph: &Graph) -> BTreeMap<(u16, u16), u8> {
    let mut cells = BTreeMap::new();
    for edge in &graph.edges {
        for pair in edge.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if a.1 == b.1 {
                for x in a.0.min(b.0)..a.0.max(b.0) {
                    *cells.entry((x, a.1)).or_default() |= 2;
                    *cells.entry((x + 1, a.1)).or_default() |= 8;
                }
            } else {
                for y in a.1.min(b.1)..a.1.max(b.1) {
                    *cells.entry((a.0, y)).or_default() |= 4;
                    *cells.entry((a.0, y + 1)).or_default() |= 1;
                }
            }
        }
    }
    cells
}
pub(crate) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    nodes: &[Node],
    theme: &Theme,
    now: u64,
    scroll: u16,
    selected: Option<usize>,
) {
    if area.is_empty() {
        return;
    }
    if nodes.is_empty() {
        widgets::empty(frame, area, "No graph nodes yet.", theme);
        return;
    }
    let graph = layout(nodes);
    if graph.table {
        widgets::line(
            frame,
            area,
            0,
            Line::styled("  NODE                     DEPENDS", theme.dim()),
        );
        let start = selected
            .unwrap_or(0)
            .saturating_sub(area.height.saturating_sub(2) as usize);
        for (row, (i, n)) in nodes
            .iter()
            .enumerate()
            .skip(start)
            .take(area.height.saturating_sub(1) as usize)
            .enumerate()
        {
            let text = format!(
                "{} {} {}",
                theme.glyph(n.state, now),
                theme.pad(&n.id, 24, false),
                n.depends.join(", ")
            );
            widgets::line(
                frame,
                area,
                row as u16 + 1,
                Line::styled(
                    theme.fit(&text, area.width as usize),
                    if Some(i) == selected {
                        theme.tint(theme.state(n.state))
                    } else {
                        theme.state(n.state)
                    },
                ),
            );
        }
        return;
    }
    let mut canvas = Buffer::empty(Rect::new(0, 0, graph.width, graph.height));
    for ((x, y), mask) in edge_cells(&graph) {
        canvas[(x, y)]
            .set_symbol(theme.edge(mask))
            .set_style(theme.faint());
    }
    for edge in &graph.edges {
        if let Some(&(x, y)) = edge.last() {
            canvas[(x, y)]
                .set_symbol(theme.arrow())
                .set_style(theme.faint());
        }
    }
    for p in &graph.nodes {
        let n = &nodes[p.index];
        let style = theme.tint(theme.state(n.state));
        let text = format!(
            " {} {} ",
            theme.glyph(n.state, now),
            theme.pad(&n.id, p.width as usize - 4, false)
        );
        Paragraph::new(Line::from(Span::styled(text, style)))
            .render(Rect::new(p.x, p.y, p.width, 1), &mut canvas);
        if let Some(bg) = style.bg {
            for y in p.top..p.top + p.height {
                for x in p.x..p.x + p.width {
                    canvas[(x, y)].set_bg(bg);
                }
            }
        }
        if Some(p.index) == selected {
            canvas[(p.x, p.y)]
                .set_symbol(theme.rail(true))
                .set_style(theme.accent());
        }
    }
    let offset = scroll.min(graph.width.saturating_sub(area.width));
    for y in 0..area.height.min(graph.height) {
        for x in 0..area.width.min(graph.width - offset) {
            let cell = &canvas[(x + offset, y)];
            if cell.symbol().width() > usize::from(area.width - x) {
                continue;
            }
            // Do not expose the continuation cell of a wide label at the left viewport edge.
            if x == 0 && offset > 0 && canvas[(offset - 1, y)].symbol().width() > 1 {
                continue;
            }
            frame.buffer_mut()[(area.x + x, area.y + y)] = cell.clone();
        }
    }
    if graph.width > area.width && area.height > graph.height {
        widgets::line(
            frame,
            area,
            graph.height,
            Line::styled(
                format!(
                    "h/l pan  {} / {}",
                    offset,
                    graph.width.saturating_sub(area.width)
                ),
                theme.dim(),
            ),
        );
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    #[test]
    fn single_blank_row() {
        let nodes = ["a", "b"].map(|id| Node {
            id: id.into(),
            depends: vec![],
            state: ItemState::Waiting,
        });
        let graph = layout(&nodes);
        assert_eq!(graph.nodes[1].top - graph.nodes[0].top, 2);
    }
}
