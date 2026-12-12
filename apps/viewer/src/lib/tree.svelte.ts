// Lazy directory tree: a node reads its subdirectories (only those, via the backend's
// dirs-only listing) the first time it is expanded, a page at a time.
import { api, toAppError, type AppError, type ArchiveId, type Cursor } from './api';
import { join, sameName } from './paths';

/** Subdirectories per tree page; more come with "さらに表示". */
export const TREE_PAGE = 200;

export class TreeNode {
  readonly name: string;
  readonly path: string;
  readonly depth: number;
  expanded = $state(false);
  /** null until first loaded. */
  children = $state<TreeNode[] | null>(null);
  next = $state<Cursor | null>(null);
  loading = $state(false);
  error = $state<AppError | null>(null);

  constructor(name: string, path: string, depth: number) {
    this.name = name;
    this.path = path;
    this.depth = depth;
  }

  async loadMore(id: ArchiveId): Promise<void> {
    if (this.loading) return;
    this.loading = true;
    this.error = null;
    try {
      const page = await api.listDir(id, this.path, this.next, TREE_PAGE, true);
      const kids = page.entries
        .filter((e) => e.kind === 'dir')
        .map((e) => new TreeNode(e.name, join(this.path, e.name), this.depth + 1));
      this.children = [...(this.children ?? []), ...kids];
      this.next = page.next;
    } catch (e) {
      this.error = toAppError(e);
    } finally {
      this.loading = false;
    }
  }

  async expand(id: ArchiveId): Promise<void> {
    this.expanded = true;
    if (this.children === null) await this.loadMore(id);
  }
}

/**
 * Expands the tree along `path` as far as the loaded pages allow and returns the
 * deepest node reached. A component beyond the first page of a huge directory is not
 * hunted for: the list still shows the directory; the tree just stops there.
 */
export async function reveal(root: TreeNode, id: ArchiveId, path: string, caseInsensitive: boolean): Promise<TreeNode> {
  let node = root;
  if (path === '') return node;
  for (const part of path.split('/')) {
    await node.expand(id);
    const child = node.children?.find((c) => sameName(c.name, part, caseInsensitive));
    if (!child) return node;
    node = child;
  }
  return node;
}
