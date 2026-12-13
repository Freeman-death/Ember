//! Iterative Tarjan strongly connected components.

/// Return a component identifier for each vertex. An edge is on a cycle
/// exactly when both its endpoints have the same component identifier.
pub(super) fn components(edges: &[Vec<usize>]) -> Vec<usize> {
    let mut state = Search::new(edges.len());
    let mut frames = Vec::new();

    for root in 0..edges.len() {
        if state.discovery[root] != usize::MAX {
            continue;
        }
        state.discover(root);
        frames.push(Frame::new(root));

        while let Some(frame) = frames.last_mut() {
            let node = frame.node;
            if let Some(&neighbor) = edges[node].get(frame.next_edge) {
                frame.next_edge += 1;
                if state.discovery[neighbor] == usize::MAX {
                    state.discover(neighbor);
                    frames.push(Frame::new(neighbor));
                } else if state.on_stack[neighbor] {
                    state.low[node] = state.low[node].min(state.discovery[neighbor]);
                }
            } else {
                state.finish(node);
                frames.pop();
                if let Some(parent) = frames.last() {
                    state.low[parent.node] = state.low[parent.node].min(state.low[node]);
                }
            }
        }
    }

    state.component
}

struct Frame {
    node: usize,
    next_edge: usize,
}

impl Frame {
    fn new(node: usize) -> Self {
        Self { node, next_edge: 0 }
    }
}

struct Search {
    discovery: Vec<usize>,
    low: Vec<usize>,
    on_stack: Vec<bool>,
    component: Vec<usize>,
    stack: Vec<usize>,
    next_index: usize,
}

impl Search {
    fn new(vertices: usize) -> Self {
        Self {
            discovery: vec![usize::MAX; vertices],
            low: vec![0; vertices],
            on_stack: vec![false; vertices],
            component: vec![0; vertices],
            stack: Vec::new(),
            next_index: 0,
        }
    }

    fn discover(&mut self, node: usize) {
        self.discovery[node] = self.next_index;
        self.low[node] = self.next_index;
        self.next_index += 1;
        self.stack.push(node);
        self.on_stack[node] = true;
    }

    fn finish(&mut self, node: usize) {
        if self.low[node] != self.discovery[node] {
            return;
        }
        while let Some(member) = self.stack.pop() {
            self.on_stack[member] = false;
            self.component[member] = node;
            if member == node {
                break;
            }
        }
    }
}
