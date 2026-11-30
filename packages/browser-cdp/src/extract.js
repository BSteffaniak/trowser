// Semantic extraction for trowser.
//
// Walks the rendered DOM (including open shadow roots) and returns the page as
// a flat list of leaf blocks in document order, in the exact serde shape of
// `trowser_render::SemanticPage`. Enclosing structure (list items, quotes,
// indented definitions) is carried on each block as its container path.
//
// Layout follows what the browser displays: inline-level content becomes text
// runs, block-level elements split paragraphs (text directly inside a block
// container becomes an anonymous paragraph), and whitespace is collapsed across
// the whole paragraph as CSS does, never per text node.
//
// Block ids live in a WeakMap keyed by DOM node, so they stay stable across
// extractions of the same document (scroll syncs, re-renders).
(() => {
  const STRONG = 1, EMPHASIS = 2, CODE = 4, STRIKE = 8, MARK = 16, MUTED = 32;
  const MAX_TABLE_ROWS = 400;
  const MAX_SELECT_OPTIONS = 50;

  window.__trowserActions = window.__trowserActions || {};
  window.__trowserActionCounter = window.__trowserActionCounter || 1;
  window.__trowserBlockIds = window.__trowserBlockIds || new WeakMap();
  window.__trowserBlockCounter = window.__trowserBlockCounter || 1;

  const blockId = (node) => {
    let id = window.__trowserBlockIds.get(node);
    if (!id) {
      id = window.__trowserBlockCounter++;
      window.__trowserBlockIds.set(node, id);
    }
    return id;
  };
  const actionId = (el) => {
    let id = el.getAttribute('data-trowser-action-id');
    if (!id) {
      id = `a-${window.__trowserActionCounter++}`;
      el.setAttribute('data-trowser-action-id', id);
    }
    window.__trowserActions[id] = el;
    return id;
  };

  const styles = new Map();
  const css = (el) => {
    let style = styles.get(el);
    if (!style) {
      style = window.getComputedStyle(el);
      styles.set(el, style);
    }
    return style;
  };
  const collapse = (value) => (value || '').replace(/\s+/g, ' ').trim();
  const tagOf = (el) => el.tagName.toLowerCase();

  const SKIP = new Set(['script', 'style', 'noscript', 'template', 'head', 'meta', 'link', 'title', 'datalist', 'option', 'optgroup', 'track', 'source', 'param', 'map', 'area']);
  const MEDIA = new Set(['video', 'audio', 'canvas', 'iframe', 'embed', 'object']);
  const BLOCK_TAGS = new Set(['p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'ul', 'ol', 'menu', 'dl', 'pre', 'table', 'blockquote', 'figure', 'hr', 'details', 'section', 'article', 'nav', 'aside', 'header', 'footer', 'main', 'form', 'fieldset']);
  const CONTROL_ROLES = new Set(['button', 'checkbox', 'radio', 'switch', 'textbox', 'searchbox', 'combobox', 'menuitemcheckbox', 'menuitemradio', 'slider', 'spinbutton']);

  const hidden = (el) => {
    if (SKIP.has(tagOf(el))) return true;
    if (el.hidden || el.getAttribute('aria-hidden') === 'true' || el.inert) return true;
    const style = css(el);
    if (!style || style.display === 'none') return true;
    if (style.visibility === 'hidden' || style.visibility === 'collapse') {
      // A visible descendant can override; treat the subtree as hidden unless one exists.
      return !el.querySelector('*') || !Array.from(el.querySelectorAll('*')).some((child) => css(child).visibility === 'visible');
    }
    if (style.display === 'contents') return false;
    const rect = el.getBoundingClientRect();
    // Collapsed or visually-hidden (screen-reader only) content is not shown.
    if (rect.width <= 1 && rect.height <= 1) {
      return style.overflow !== 'visible' || !el.firstChild || tagOf(el) === 'details';
    }
    // Positioned far off the page (skip links, off-canvas menus). Document
    // coordinates: content merely scrolled out of view is still on the page.
    if (rect.right + window.scrollX < -500 || rect.bottom + window.scrollY < -500) return true;
    return false;
  };

  const geometry = (rect) => ({
    x: rect.x + window.scrollX,
    y: rect.y + window.scrollY,
    width: rect.width,
    height: rect.height,
  });
  const layoutOf = (el) => geometry(el.getBoundingClientRect());
  const rangeLayout = (first, last) => {
    try {
      const range = document.createRange();
      range.setStartBefore(first);
      range.setEndAfter(last);
      return geometry(range.getBoundingClientRect());
    } catch (_) {
      return null;
    }
  };

  const regionOf = (el, inherited) => {
    const tag = tagOf(el);
    const role = (el.getAttribute('role') || '').toLowerCase();
    if (tag === 'main' || role === 'main') return 'Main';
    if (tag === 'article' || role === 'article') return inherited === 'Unknown' ? 'Main' : inherited;
    if (tag === 'nav' || role === 'navigation') return 'Navigation';
    if (tag === 'aside' || role === 'complementary') return 'Aside';
    const sectioning = el.parentElement && el.parentElement.closest('article,aside,main,nav,section');
    if ((tag === 'header' && !sectioning) || role === 'banner') return 'Header';
    if ((tag === 'footer' && !sectioning) || role === 'contentinfo') return 'Footer';
    return inherited;
  };

  // Children as rendered: an open shadow root replaces light children, and
  // slots render their assigned nodes.
  const renderedChildren = (node) => {
    const source = node.shadowRoot ? node.shadowRoot.childNodes : node.childNodes;
    const out = [];
    for (const child of source) {
      if (child.nodeType === Node.ELEMENT_NODE && tagOf(child) === 'slot') {
        const assigned = child.assignedNodes({ flatten: true });
        out.push(...(assigned.length ? assigned : child.childNodes));
      } else {
        out.push(child);
      }
    }
    return out;
  };

  const isControl = (el) => {
    const tag = tagOf(el);
    if (tag === 'input') return el.type !== 'hidden';
    if (tag === 'button' || tag === 'select' || tag === 'textarea') return true;
    const role = (el.getAttribute('role') || '').toLowerCase();
    return CONTROL_ROLES.has(role) || el.isContentEditable && el.getAttribute('contenteditable') !== null;
  };

  const isInlineLevel = (el) => {
    const display = css(el).display;
    return display.startsWith('inline') || display === 'ruby';
  };

  const isBigImage = (el) => {
    const rect = el.getBoundingClientRect();
    return rect.width >= 64 && rect.height >= 40;
  };

  const labelledBy = (el) => {
    const ids = (el.getAttribute('aria-labelledby') || '').split(/\s+/).filter(Boolean);
    return collapse(ids.map((id) => {
      const target = document.getElementById(id);
      return target ? target.innerText || target.textContent : '';
    }).join(' '));
  };
  // Accessible name of an element whose own text is empty (icon links/buttons).
  const iconName = (el) => {
    const direct = collapse(el.getAttribute('aria-label') || labelledBy(el));
    if (direct) return direct;
    const img = el.querySelector('img[alt]');
    if (img && collapse(img.alt)) return collapse(img.alt);
    const svgTitle = el.querySelector('svg title');
    if (svgTitle && collapse(svgTitle.textContent)) return collapse(svgTitle.textContent);
    const svg = el.querySelector('svg[aria-label]');
    return svg ? collapse(svg.getAttribute('aria-label')) : '';
  };

  const bodyFontSize = document.body ? parseFloat(css(document.body).fontSize) || 16 : 16;
  const styleFlags = (el, inherited) => {
    let flags = inherited;
    const tag = tagOf(el);
    const style = css(el);
    if (tag === 'b' || tag === 'strong' || Number(style.fontWeight) >= 600) flags |= STRONG;
    if (tag === 'em' || tag === 'i' || tag === 'cite' || tag === 'var' || style.fontStyle === 'italic') flags |= EMPHASIS;
    if (['code', 'kbd', 'samp', 'tt'].includes(tag) || /mono/i.test(style.fontFamily)) flags |= CODE;
    if (['s', 'del', 'strike'].includes(tag) || (style.textDecorationLine || '').includes('line-through')) flags |= STRIKE;
    if (tag === 'mark') flags |= MARK;
    // Text set noticeably smaller than the body is secondary (metadata, fine print).
    if (bodyFontSize && parseFloat(style.fontSize) < bodyFontSize * 0.85) flags |= MUTED;
    return flags;
  };

  // ---- inline content ------------------------------------------------------

  // Normalize raw runs into the model: collapse whitespace across run
  // boundaries, trim the paragraph edges, merge equal neighbours.
  const finishRuns = (raw) => {
    const out = [];
    let pendingSpace = false;
    let started = false;
    for (const run of raw) {
      let text = run.pre ? run.text : run.text.replace(/[ \t\n\r\f]+/g, ' ');
      if (run.hard) {
        pendingSpace = false;
        if (!started) continue;
        text = '\n';
      } else if (!run.pre) {
        if (text.startsWith(' ')) {
          pendingSpace = started;
          text = text.slice(1);
        }
        if (!text) continue;
        if (pendingSpace) {
          // A space between two runs belongs to the side that is not a link,
          // so links never start or end with one.
          const previous = out[out.length - 1];
          if (previous && !previous.link) previous.text += ' ';
          else if (previous && run.link) out.push({ text: ' ', style: 0, link: null });
          else text = ` ${text}`;
        }
        pendingSpace = text.endsWith(' ');
        if (pendingSpace) text = text.slice(0, -1);
      }
      if (!text) continue;
      started = true;
      const last = out[out.length - 1];
      const link = run.link || null;
      if (last && last.style === run.style && JSON.stringify(last.link) === JSON.stringify(link)) {
        last.text += text;
      } else {
        out.push({ text, style: run.style, link });
      }
    }
    // A line break at the end shows nothing.
    while (out.length && out[out.length - 1].text.endsWith('\n')) {
      const last = out[out.length - 1];
      last.text = last.text.replace(/\n+$/, '');
      if (!last.text) out.pop();
    }
    return out.filter((run) => run.text.length);
  };

  const preformatted = (el) => /^pre/.test(css(el).whiteSpace || '');

  // The box of the last line a text node occupies.
  const lastLineBox = (text) => {
    try {
      const range = document.createRange();
      range.selectNodeContents(text);
      const lines = range.getClientRects();
      return lines.length ? lines[lines.length - 1] : null;
    } catch (_) {
      return null;
    }
  };

  // Collect the inline content of `node` into `acc.runs`. Controls and large
  // images found inside it are returned in `acc.deferred` as blocks to place
  // after the paragraph.
  const collectInline = (node, flags, link, acc, ctx) => {
    if (node.nodeType === Node.TEXT_NODE) {
      if (node.data) {
        acc.runs.push({ text: node.data, style: flags, link, pre: acc.pre });
        acc.first = acc.first || node;
        acc.last = node;
        if (node.data.trim()) acc.lastBox = lastLineBox(node);
      }
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE || hidden(node)) return;
    const el = node;
    const tag = tagOf(el);
    // A label's text names its control; the control block carries it.
    if (tag === 'label' && el.control && !hidden(el.control)) {
      for (const child of renderedChildren(el)) {
        if (child.nodeType === Node.ELEMENT_NODE) collectInline(child, flags, link, acc, ctx);
      }
      return;
    }
    if (tag === 'br') {
      acc.runs.push({ text: '\n', style: flags, link, hard: true });
      return;
    }
    if (isControl(el)) {
      acc.deferred.push(...controlBlocks(el, ctx));
      return;
    }
    if (tag === 'img' || tag === 'picture' || tag === 'svg') {
      const img = tag === 'picture' ? el.querySelector('img') : el;
      if (img && tag !== 'svg' && isBigImage(el)) {
        acc.deferred.push(imageBlock(img, ctx, link));
      } else if (link && img && tag !== 'svg' && collapse(img.alt)) {
        acc.runs.push({ text: ` ${collapse(img.alt)} `, style: flags, link });
      }
      return;
    }
    if (MEDIA.has(tag)) {
      acc.deferred.push(mediaBlock(el, ctx));
      return;
    }
    // Inline neighbours the page separates with margins or padding rather
    // than whitespace ("Name" then "new" in a nav bar) get a space.
    const lines = el.getClientRects();
    const firstLine = lines.length ? lines[0] : null;
    if (acc.lastBox && firstLine && firstLine.width > 0 && Math.abs(firstLine.top - acc.lastBox.top) < 4 && firstLine.left - acc.lastBox.right > 3) {
      acc.runs.push({ text: ' ', style: flags, link: null });
    }
    let childLink = link;
    if (tag === 'a' && el.hasAttribute('href')) {
      childLink = { url: el.href || '', action_id: actionId(el) };
    }
    const childFlags = styleFlags(el, flags);
    const before = acc.runs.length;
    const block = !isInlineLevel(el) && css(el).display !== 'contents';
    if (block) acc.runs.push({ text: ' ', style: flags, link });
    const pre = acc.pre;
    acc.pre = pre || preformatted(el);
    for (const child of renderedChildren(el)) collectInline(child, childFlags, childLink, acc, ctx);
    acc.pre = pre;
    if (block) acc.runs.push({ text: ' ', style: flags, link });
    const endLine = lines.length ? lines[lines.length - 1] : null;
    if (endLine && endLine.width > 0) acc.lastBox = endLine;
    // A link or button whose visible content is only icons gets its accessible name.
    if (childLink !== link && !acc.runs.slice(before).some((run) => run.text.trim())) {
      const name = iconName(el);
      if (name) acc.runs.push({ text: name, style: childFlags, link: childLink });
    }
  };

  const inlineRuns = (el, ctx, extraFlags = 0) => {
    const acc = { runs: [], deferred: [], first: null, last: null, pre: preformatted(el) };
    for (const child of renderedChildren(el)) collectInline(child, styleFlags(el, extraFlags), ctx.link || null, acc, ctx);
    return { runs: finishRuns(acc.runs), deferred: acc.deferred };
  };

  // ---- blocks --------------------------------------------------------------

  const blocks = [];
  const emit = (id, kind, ctx, layout) => {
    blocks.push({ id, kind, region: ctx.region, containers: ctx.containers, layout });
  };
  const withContainer = (ctx, container) => ({ ...ctx, containers: [...ctx.containers, container] });

  const imageBlock = (img, ctx, link = ctx.link) => ({
    id: blockId(img),
    kind: {
      Image: {
        alt: collapse(img.alt || img.getAttribute('aria-label') || img.title),
        url: img.currentSrc || img.src || '',
        width: img.naturalWidth || null,
        height: img.naturalHeight || null,
        preview: null,
        link: link || null,
      },
    },
    region: ctx.region,
    containers: ctx.containers,
    layout: layoutOf(img),
  });

  const mediaKind = (tag) => ({ video: 'Video', audio: 'Audio', canvas: 'Canvas', iframe: 'Iframe', embed: 'Embed', object: 'Object' }[tag] || 'Unknown');
  const finiteSeconds = (value) => (Number.isFinite(value) && value >= 0 ? Math.round(value) : null);
  const mediaBlock = (el, ctx) => {
    const tag = tagOf(el);
    const sources = [];
    const add = (url, mimeType = '', media = '') => {
      const clean = collapse(url);
      if (clean && !sources.some((source) => source.url === clean)) {
        sources.push({ url: clean, mime_type: collapse(mimeType), media: collapse(media) });
      }
    };
    add(el.currentSrc || el.src || el.data || '');
    for (const source of el.querySelectorAll('source')) add(source.src || source.getAttribute('src') || '', source.type || '', source.media || '');
    const figure = el.closest('figure');
    const caption = figure && figure.querySelector('figcaption');
    const playable = tag === 'video' || tag === 'audio';
    return {
      id: blockId(el),
      kind: {
        Media: {
          action_id: playable ? actionId(el) : null,
          kind: mediaKind(tag),
          label: collapse(el.getAttribute('aria-label') || el.title || (caption && caption.innerText) || el.name || ''),
          source_url: (sources[0] || { url: '' }).url,
          poster_url: tag === 'video' ? collapse(el.poster || '') : '',
          sources,
          width: el.videoWidth || el.naturalWidth || el.clientWidth || null,
          height: el.videoHeight || el.naturalHeight || el.clientHeight || null,
          state: {
            duration_seconds: finiteSeconds(el.duration),
            current_time_seconds: finiteSeconds(el.currentTime),
            paused: playable ? Boolean(el.paused) : false,
            muted: playable ? Boolean(el.muted) : false,
            controls: playable ? Boolean(el.controls) : false,
          },
          preview: null,
        },
      },
      region: ctx.region,
      containers: ctx.containers,
      layout: layoutOf(el),
    };
  };

  const controlLabel = (el) => {
    const fromLabel = el.labels && el.labels.length ? collapse(Array.from(el.labels).map((label) => label.innerText).join(' ')) : '';
    return collapse(
      el.getAttribute('aria-label')
      || labelledBy(el)
      || fromLabel
      || (['button', 'submit', 'reset'].includes(el.type) && tagOf(el) === 'input' ? el.value : '')
      || (tagOf(el) !== 'input' && tagOf(el) !== 'select' && tagOf(el) !== 'textarea' ? el.innerText || iconName(el) : '')
      || el.title
      || el.placeholder
      || el.name
      || '',
    );
  };
  const controlBlocks = (el, ctx) => {
    const tag = tagOf(el);
    const role = (el.getAttribute('role') || '').toLowerCase();
    const type = (el.type || '').toLowerCase();
    let kind = 'Other';
    let value = '';
    let checked = null;
    let options = [];
    if (tag === 'select' || role === 'combobox') {
      kind = 'Select';
      if (tag === 'select') {
        options = Array.from(el.options).slice(0, MAX_SELECT_OPTIONS).map((option) => collapse(option.text));
        value = el.selectedIndex >= 0 ? collapse(el.options[el.selectedIndex].text) : '';
      } else {
        value = collapse(el.value || el.textContent);
      }
    } else if (tag === 'textarea') {
      kind = 'TextArea';
      value = el.value || '';
    } else if (tag === 'input') {
      if (['button', 'submit', 'reset', 'image'].includes(type)) kind = 'Button';
      else if (type === 'checkbox') kind = 'Checkbox';
      else if (type === 'radio') kind = 'Radio';
      else if (type === 'password') kind = 'Password';
      else if (['range', 'color', 'file'].includes(type)) kind = 'Other';
      else kind = 'TextInput';
      if (kind === 'Checkbox' || kind === 'Radio') checked = Boolean(el.checked);
      // Never extract what a password field holds.
      if (kind === 'TextInput') value = el.value || '';
    } else if (tag === 'button' || role === 'button') {
      kind = 'Button';
    } else if (role === 'checkbox' || role === 'switch' || role === 'menuitemcheckbox') {
      kind = 'Checkbox';
      checked = el.getAttribute('aria-checked') === 'true';
    } else if (role === 'radio' || role === 'menuitemradio') {
      kind = 'Radio';
      checked = el.getAttribute('aria-checked') === 'true';
    } else if (role === 'textbox' || role === 'searchbox' || el.isContentEditable) {
      kind = el.getAttribute('aria-multiline') === 'true' ? 'TextArea' : 'TextInput';
      value = collapse(el.innerText);
    }
    return [{
      id: blockId(el),
      kind: {
        Control: {
          action_id: actionId(el),
          kind,
          label: controlLabel(el),
          value,
          placeholder: collapse(el.placeholder || el.getAttribute('aria-placeholder') || ''),
          checked,
          options,
          disabled: Boolean(el.disabled) || el.getAttribute('aria-disabled') === 'true',
        },
      },
      region: ctx.region,
      containers: ctx.containers,
      layout: layoutOf(el),
    }];
  };

  const pushDeferred = (deferred) => {
    for (const block of deferred) blocks.push(block);
  };

  const paragraph = (el, ctx, extraFlags = 0) => {
    const { runs, deferred } = inlineRuns(el, ctx, extraFlags);
    if (runs.length) emit(blockId(el), { Paragraph: { runs } }, ctx, layoutOf(el));
    pushDeferred(deferred);
  };

  const heading = (el, level, ctx) => {
    const { runs, deferred } = inlineRuns(el, ctx);
    if (runs.length) emit(blockId(el), { Heading: { level, runs } }, ctx, layoutOf(el));
    pushDeferred(deferred);
  };

  // Text directly inside a block container, between its block-level children,
  // forms anonymous paragraphs.
  const flow = (el, ctx) => {
    let acc = null;
    const flush = () => {
      if (!acc) return;
      const runs = finishRuns(acc.runs);
      if (runs.length) {
        emit(blockId(acc.first || acc.anchor), { Paragraph: { runs } }, ctx, acc.first ? rangeLayout(acc.first, acc.last) : layoutOf(acc.anchor));
      }
      pushDeferred(acc.deferred);
      acc = null;
    };
    const flags = styleFlags(el, 0);
    for (const child of renderedChildren(el)) {
      if (child.nodeType === Node.TEXT_NODE) {
        if (!acc) acc = { runs: [], deferred: [], first: null, last: null, anchor: el, pre: preformatted(el) };
        collectInline(child, flags, ctx.link || null, acc, ctx);
        continue;
      }
      if (child.nodeType !== Node.ELEMENT_NODE || hidden(child)) continue;
      if (isBlockLevel(child)) {
        flush();
        block(child, ctx);
      } else {
        if (!acc) acc = { runs: [], deferred: [], first: null, last: null, anchor: child, pre: preformatted(el) };
        const before = acc.runs.length;
        collectInline(child, flags, ctx.link || null, acc, ctx);
        if (acc.runs.length > before && !acc.first) acc.first = child;
        if (acc.runs.length > before) acc.last = child;
      }
    }
    flush();
  };

  const isBlockLevel = (el) => {
    const tag = tagOf(el);
    if (BLOCK_TAGS.has(tag) || tag === 'li' || tag === 'dt' || tag === 'dd') return true;
    if (isControl(el)) return !isInlineLevel(el);
    if (tag === 'img' || tag === 'picture') return isBigImage(el);
    if (MEDIA.has(tag)) return true;
    const display = css(el).display;
    if (display === 'contents') return containsBlockLevel(el);
    if (isInlineLevel(el)) return false;
    return true;
  };
  // Whether `el` has block-level content of its own. Empty decorative
  // blocks (an icon's wrapper) do not count.
  const hasContent = (el) => Boolean((el.textContent || '').trim()) || Boolean(el.querySelector('img,input,select,textarea,button,video,audio,canvas,iframe,table'));
  const containsBlockLevel = (el) => renderedChildren(el).some((child) => child.nodeType === Node.ELEMENT_NODE && !hidden(child) && isBlockLevel(child) && hasContent(child));

  // A horizontal flex/grid row of short items (a nav bar, a toolbar of links)
  // reads best as one line.
  const isInlineRow = (el) => {
    const style = css(el);
    const horizontal = (style.display.endsWith('flex') && !style.flexDirection.startsWith('column'))
      || (style.display.endsWith('grid') && (style.gridTemplateColumns || '').trim().split(/\s+/).length > 1);
    if (!horizontal) return false;
    const children = Array.from(el.children).filter((child) => !hidden(child));
    if (children.length < 2 || children.length > 24) return false;
    const rects = children.map((child) => child.getBoundingClientRect());
    const top = Math.min(...rects.map((rect) => rect.top));
    const sameLine = rects.every((rect) => rect.top < top + 24);
    if (!sameLine) return false;
    const text = collapse(el.innerText || '');
    if (text.length > 240) return false;
    return !el.querySelector('p,h1,h2,h3,h4,h5,h6,pre,table,blockquote,ul ul,ol ol,input,select,textarea,video,audio,iframe');
  };
  const inlineRow = (el, ctx) => {
    const acc = { runs: [], deferred: [], first: null, last: null, pre: false };
    const items = Array.from(el.children).filter((child) => !hidden(child));
    items.forEach((child, index) => {
      const before = acc.runs.length;
      collectInline(child, 0, null, acc, ctx);
      const added = acc.runs.slice(before).some((run) => run.text.trim());
      if (added && index < items.length - 1) acc.runs.push({ text: ' · ', style: 0, link: null, pre: true, separator: true });
    });
    // Drop a trailing separator left by empty final items.
    while (acc.runs.length && acc.runs[acc.runs.length - 1].separator) acc.runs.pop();
    const runs = finishRuns(acc.runs);
    if (runs.length) emit(blockId(el), { Paragraph: { runs } }, ctx, layoutOf(el));
    pushDeferred(acc.deferred);
  };

  const listMarker = (list, index, depth) => {
    const style = css(list).listStyleType;
    if (style === 'none') return '';
    const tag = tagOf(list);
    if (tag === 'ol') {
      const start = list.hasAttribute('start') ? Number(list.getAttribute('start')) : 1;
      const n = list.reversed ? start - index : start + index;
      const type = list.getAttribute('type') || '';
      if (type === 'a' || style === 'lower-alpha' || style === 'lower-latin') return `${String.fromCharCode(96 + ((n - 1) % 26) + 1)}.`;
      if (type === 'A' || style === 'upper-alpha' || style === 'upper-latin') return `${String.fromCharCode(64 + ((n - 1) % 26) + 1)}.`;
      return `${n}.`;
    }
    return ['•', '◦', '▪'][Math.min(depth, 2)];
  };
  const list = (el, ctx) => {
    if (isInlineRow(el)) {
      inlineRow(el, ctx);
      return;
    }
    const depth = ctx.containers.filter((container) => container.ListItem && container.ListItem.marker).length;
    const items = Array.from(el.children).filter((child) => tagOf(child) === 'li' && !hidden(child));
    items.forEach((li, index) => {
      const marker = listMarker(el, index, depth);
      flow(li, withContainer(ctx, { ListItem: { item: blockId(li), marker } }));
    });
    // Non-item children (rare, invalid HTML) still render.
    for (const child of Array.from(el.children)) {
      if (tagOf(child) !== 'li' && !hidden(child)) block(child, ctx);
    }
  };

  const definitionList = (el, ctx) => {
    for (const child of Array.from(el.children)) {
      if (hidden(child)) continue;
      const tag = tagOf(child);
      if (tag === 'dt') paragraph(child, ctx, STRONG);
      else if (tag === 'dd') flow(child, withContainer(ctx, 'Indent'));
      else if (tag === 'div') definitionList(child, ctx);
      else block(child, ctx);
    }
  };

  const isNumeric = (text) => /^[\s$€£¥%+\-−]*[\d][\d.,\s]*[%kKmMbB]?\s*$/.test(text);
  const isDataTable = (table) => {
    const role = (table.getAttribute('role') || '').toLowerCase();
    if (role === 'presentation' || role === 'none') return false;
    if (table.querySelector('table')) return false;
    if (table.caption || table.tHead || table.querySelector('th') || ['table', 'grid', 'treegrid'].includes(role)) return true;
    const rows = Array.from(table.rows).filter((row) => !hidden(row));
    if (rows.length < 2) return false;
    const counts = new Set(rows.map((row) => row.cells.length));
    if (counts.size !== 1 || rows[0].cells.length < 2) return false;
    return !rows.some((row) => Array.from(row.cells).some((cell) => containsBlockLevel(cell)));
  };
  const dataTable = (el, ctx) => {
    const rows = [];
    for (const row of Array.from(el.rows).slice(0, MAX_TABLE_ROWS)) {
      if (hidden(row)) continue;
      const inHead = row.parentElement && tagOf(row.parentElement) === 'thead';
      const cells = Array.from(row.cells).filter((cell) => !hidden(cell)).map((cell) => {
        const { runs } = inlineRuns(cell, ctx);
        const text = runs.map((run) => run.text).join('');
        return {
          runs,
          header: tagOf(cell) === 'th',
          colspan: Math.max(1, Math.min(cell.colSpan || 1, 64)),
          numeric: Boolean(text) && isNumeric(text),
        };
      });
      if (!cells.some((cell) => cell.runs.length)) continue;
      rows.push({ header: inHead || cells.every((cell) => cell.header), cells });
    }
    if (!rows.length) return;
    const caption = el.caption ? inlineRuns(el.caption, ctx).runs : [];
    emit(blockId(el), { Table: { caption, rows } }, ctx, layoutOf(el));
  };
  // A table used for page layout: each row reads as one line of its cells'
  // inline content, unless a cell holds block structure of its own.
  const layoutTable = (el, ctx) => {
    for (const row of Array.from(el.rows)) {
      if (row.closest('table') !== el || hidden(row)) continue;
      const cells = Array.from(row.cells).filter((cell) => !hidden(cell));
      if (cells.some((cell) => containsBlockLevel(cell))) {
        for (const cell of cells) flow(cell, ctx);
        continue;
      }
      const acc = { runs: [], deferred: [], first: null, last: null, pre: false };
      for (const cell of cells) {
        collectInline(cell, 0, null, acc, ctx);
        acc.runs.push({ text: ' ', style: 0, link: null });
      }
      const runs = finishRuns(acc.runs);
      if (runs.length) emit(blockId(row), { Paragraph: { runs } }, ctx, layoutOf(row));
      pushDeferred(acc.deferred);
    }
  };

  const details = (el, ctx) => {
    const summary = Array.from(el.children).find((child) => tagOf(child) === 'summary');
    if (summary) {
      const { runs } = inlineRuns(summary, ctx);
      emit(blockId(summary), { Disclosure: { runs: runs.length ? runs : [{ text: 'Details', style: 0, link: null }], open: el.open, action_id: actionId(summary) } }, ctx, layoutOf(summary));
    }
    if (!el.open) return;
    for (const child of renderedChildren(el)) {
      if (child === summary) continue;
      if (child.nodeType === Node.ELEMENT_NODE && !hidden(child)) block(child, ctx);
      else if (child.nodeType === Node.TEXT_NODE && child.data.trim()) emit(blockId(child), { Paragraph: { runs: [{ text: collapse(child.data), style: 0, link: null }] } }, ctx, null);
    }
  };

  const block = (el, parentCtx) => {
    if (hidden(el)) return;
    const ctx = { ...parentCtx, region: regionOf(el, parentCtx.region) };
    const tag = tagOf(el);
    // A link displayed as a block (a card) links everything inside it.
    if (tag === 'a' && el.hasAttribute('href')) ctx.link = { url: el.href || '', action_id: actionId(el) };
    const role = (el.getAttribute('role') || '').toLowerCase();
    if (/^h[1-6]$/.test(tag)) return heading(el, Number(tag[1]), ctx);
    if (role === 'heading') return heading(el, Number(el.getAttribute('aria-level')) || 2, ctx);
    if (isControl(el)) return pushDeferred(controlBlocks(el, ctx));
    switch (tag) {
      case 'p':
        return paragraph(el, ctx);
      case 'pre': {
        const code = el.querySelector('code');
        const language = code ? Array.from(code.classList).find((name) => name.startsWith('language-') || name.startsWith('lang-')) : null;
        const text = (el.innerText || el.textContent || '').replace(/\n{4,}/g, '\n\n\n').replace(/\s+$/, '');
        if (text) emit(blockId(el), { Code: { text, language: language ? language.replace(/^lang(uage)?-/, '') : null } }, ctx, layoutOf(el));
        return;
      }
      case 'table':
        return isDataTable(el) ? dataTable(el, ctx) : layoutTable(el, ctx);
      case 'ul':
      case 'ol':
      case 'menu':
        return list(el, ctx);
      case 'dl':
        return definitionList(el, ctx);
      case 'blockquote':
        return flow(el, withContainer(ctx, 'Quote'));
      case 'details':
        return details(el, ctx);
      case 'hr':
        return emit(blockId(el), 'Rule', ctx, layoutOf(el));
      case 'img':
        return blocks.push(imageBlock(el, ctx));
      case 'picture': {
        const img = el.querySelector('img');
        if (img) blocks.push(imageBlock(img, ctx));
        return;
      }
      case 'figcaption':
        return paragraph(el, ctx, EMPHASIS);
      case 'svg':
        return;
      default:
        break;
    }
    if (MEDIA.has(tag)) return blocks.push(mediaBlock(el, ctx));
    if (isInlineRow(el)) return inlineRow(el, ctx);
    return flow(el, ctx);
  };

  if (document.body) block(document.body, { region: 'Unknown', containers: [] });

  return JSON.stringify({
    url: location.href,
    title: document.title,
    blocks,
    scroll_y_px: Math.max(0, Math.round(window.scrollY || 0)),
  });
})()
