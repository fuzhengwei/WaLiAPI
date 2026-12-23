import { useCallback, useRef, useState } from "react";

/**
 * 鼠标事件实现的列表拖拽排序 Hook。
 *
 * 背景：桌面端 Tauri 开启 dragDropEnabled:true 后（知识库文件拖入导入依赖它），
 * tao 在窗口层接管了 OS 级拖放，WebView 的 HTML5 drag 事件（dragstart/
 * dragover/drop）不会触发，基于 HTML5 DnD 的拖拽排序在桌面端完全失效
 * （见 runtime.ts onFileDrop 注释）。本 Hook 改用 mousedown/mousemove/
 * mouseup 实现排序，桌面端与浏览器端均可工作，且互不依赖。
 *
 * 用法：
 *   const sort = useMouseListSort(channels, true, ids => commitReorder(ids));
 *   卡片元素加 data-sort-id={item.id}，拖拽手柄 onMouseDown={e => sort.start(e, item.id)}。
 */
export function useMouseListSort<T extends { id: string }>(
  items: T[],
  enabled: boolean,
  onCommit: (orderedIds: string[]) => void,
) {
  const [draggedId, setDraggedId] = useState<string | null>(null);
  const [dragOverId, setDragOverId] = useState<string | null>(null);
  const dragRef = useRef<{ id: string } | null>(null);
  const overRef = useRef<string | null>(null);
  const movedRef = useRef(false);
  const itemsRef = useRef(items);
  itemsRef.current = items;

  const handleMove = useCallback((e: MouseEvent) => {
    if (!dragRef.current) return;
    movedRef.current = true;
    const el = document.elementFromPoint(e.clientX, e.clientY)?.closest("[data-sort-id]");
    const id = el ? el.getAttribute("data-sort-id") : null;
    const next = id && id !== dragRef.current.id ? id : null;
    if (next !== overRef.current) {
      overRef.current = next;
      setDragOverId(next);
    }
  }, []);

  const finish = useCallback(() => {
    const dragId = dragRef.current?.id ?? null;
    const targetId = overRef.current;
    dragRef.current = null;
    overRef.current = null;
    window.removeEventListener("mousemove", handleMove);
    window.removeEventListener("mouseup", finish);
    document.body.classList.remove("select-none");
    setDraggedId(null);
    setDragOverId(null);
    // 拖拽结束时吞掉本次派生的 click，避免误触目标卡片的展开/折叠
    if (movedRef.current) {
      window.addEventListener("click", (e) => { e.stopPropagation(); e.preventDefault(); }, { capture: true, once: true });
      movedRef.current = false;
    }
    if (!dragId || !targetId || dragId === targetId) return;
    const list = itemsRef.current;
    const fromIdx = list.findIndex(x => x.id === dragId);
    const toIdx = list.findIndex(x => x.id === targetId);
    if (fromIdx === -1 || toIdx === -1) return;
    const next = [...list];
    const [moved] = next.splice(fromIdx, 1);
    next.splice(toIdx, 0, moved);
    onCommit(next.map(x => x.id));
  }, [handleMove, onCommit]);

  const start = useCallback((e: React.MouseEvent, id: string) => {
    if (!enabled) return;
    if (e.button !== 0) return;
    // preventDefault 阻止拖拽期间的文本选中与原生 HTML5 drag 启动
    e.preventDefault();
    e.stopPropagation();
    movedRef.current = false;
    dragRef.current = { id };
    setDraggedId(id);
    document.body.classList.add("select-none");
    window.addEventListener("mousemove", handleMove);
    window.addEventListener("mouseup", finish);
  }, [enabled, finish, handleMove]);

  return { draggedId, dragOverId, start };
}
