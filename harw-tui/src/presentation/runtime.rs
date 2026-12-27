//! App dialect for one authorized, already reduced conversation snapshot.
//! The host owns ranking, lifecycle, permissions and delta ordering. The
//! compiler has no backlog and borrows only the current frame's inputs.

/// A ranked run supplied by the host. Identity is independent of rank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveSlot {
    pub(crate) run_id: String,
    pub(crate) role: String,
    pub(crate) pinned: bool,
    pub(crate) terminal: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Node<'a> {
    Cell(usize),
    /// Preserve the canonical anchor while its body is shown in a live slot.
    Home { index: usize, below: bool },
    Agent(&'a LiveSlot),
    More(usize),
    Reasoning(&'a str),
    /// Provisional literal text. Only committed replies use Markdown.
    Answer(&'a str),
}

pub(crate) struct Snapshot<'a> {
    pub(crate) cells: usize,
    pub(crate) insert_at: usize,
    pub(crate) ranked: &'a [LiveSlot],
    pub(crate) more: usize,
    pub(crate) reasoning: &'a str,
    pub(crate) answer: &'a str,
}

impl<'a> Snapshot<'a> {
    /// Emit in reading order. The lead agent sits nearest the composer.
    /// The port resolves each cell against this exact transcript. A clear
    /// discards the projection before any canonical indices are reused.
    pub(crate) fn compile(self, is_home: impl Fn(usize) -> bool, mut emit: impl FnMut(Node<'a>)) {
        let insert = self.insert_at.min(self.cells);
        for index in 0..=self.cells {
            if index == insert {
                if self.more > 0 {
                    emit(Node::More(self.more));
                }
                for run in self.ranked.iter().rev() {
                    emit(Node::Agent(run));
                }
            }
            if index < self.cells {
                emit(if is_home(index) {
                    Node::Home {
                        index,
                        below: index < insert,
                    }
                } else {
                    Node::Cell(index)
                });
            }
        }
        if !self.reasoning.is_empty() {
            emit(Node::Reasoning(self.reasoning));
        }
        if !self.answer.is_empty() {
            emit(Node::Answer(self.answer));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranked_children_keep_distinct_ids_and_previews_never_become_cells() {
        let lead = LiveSlot {
            run_id: "a".into(),
            role: "worker".into(),
            pinned: true,
            terminal: false,
        };
        let other = LiveSlot {
            run_id: "b".into(),
            pinned: false,
            ..lead.clone()
        };
        let ranked = [lead, other];
        let mut nodes = Vec::new();
        Snapshot {
            cells: 3,
            insert_at: 1,
            ranked: &ranked,
            more: 2,
            reasoning: "same",
            answer: "/run same",
        }
        .compile(|i| i != 1, |node| nodes.push(node));
        assert_eq!(
            nodes,
            [
                Node::Home { index: 0, below: true },
                Node::More(2),
                Node::Agent(&ranked[1]),
                Node::Agent(&ranked[0]),
                Node::Cell(1),
                Node::Home { index: 2, below: false },
                Node::Reasoning("same"),
                Node::Answer("/run same"),
            ]
        );
    }
}
