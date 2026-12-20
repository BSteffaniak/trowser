// Page inspection for differential testing: the DOM after load and scripts,
// the requested computed style properties per element, and each element's
// border box in document CSS pixels. Called with the property names.
(function (properties) {
  const scrollX = window.scrollX;
  const scrollY = window.scrollY;
  function element(el) {
    const attributes = {};
    for (const attribute of Array.from(el.attributes)) {
      attributes[attribute.name.toLowerCase()] = attribute.value;
    }
    const computed = window.getComputedStyle(el);
    const style = {};
    for (const name of properties) {
      const value = computed.getPropertyValue(name);
      if (value !== '') {
        style[name] = value;
      }
    }
    let rect = null;
    if (el.getClientRects().length > 0) {
      const box = el.getBoundingClientRect();
      rect = {
        x: box.left + scrollX,
        y: box.top + scrollY,
        width: box.width,
        height: box.height,
      };
    }
    const children = [];
    for (const child of Array.from(el.childNodes)) {
      if (child.nodeType === Node.ELEMENT_NODE) {
        children.push(Object.assign({ type: 'element' }, element(child)));
      } else if (child.nodeType === Node.TEXT_NODE) {
        children.push({ type: 'text', text: child.data });
      }
    }
    return { tag: el.localName.toLowerCase(), attributes, style, rect, children };
  }
  const root = document.documentElement;
  return root ? element(root) : null;
})
