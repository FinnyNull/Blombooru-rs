/* Admin → Toolkit tab. Renders the Blombooru Toolkit controls using the state
   API exposed by /static/js/toolkit.js (which loads before this script). */
(function () {
  'use strict';

  function ready(fn) {
    if (document.readyState === 'loading') {
      document.addEventListener('DOMContentLoaded', fn);
    } else {
      fn();
    }
  }

  ready(function () {
    const host = document.getElementById('toolkit-feature-groups');
    if (!host) return;

    const tk = window.BlombooruToolkit;
    if (!tk) {
      host.innerHTML = '<p class="text-xs text-secondary">Toolkit failed to load.</p>';
      return;
    }

    // Preserve the order the groups appear in the toolkit definition.
    const groups = [];
    tk.features.forEach(function (feature) {
      let group = groups.find(function (g) { return g.name === feature.group; });
      if (!group) {
        group = { name: feature.group, items: [] };
        groups.push(group);
      }
      group.items.push(feature);
    });

    groups.forEach(function (group) {
      const section = document.createElement('div');

      const heading = document.createElement('h3');
      heading.className =
        'text-xs font-bold uppercase tracking-wide border-b mb-2 pb-2';
      heading.textContent = group.name;
      section.appendChild(heading);

      group.items.forEach(function (feature) {
        const row = document.createElement('label');
        row.className = 'flex items-center gap-2 py-1 text-xs cursor-pointer';

        const checkbox = document.createElement('input');
        checkbox.type = 'checkbox';
        checkbox.className = 'h-4 w-4 accent-primary cursor-pointer';
        checkbox.checked = tk.isOn(feature.id);
        checkbox.addEventListener('change', function () {
          tk.setOn(feature.id, checkbox.checked);
        });

        const text = document.createElement('span');
        text.textContent = feature.label;

        row.appendChild(checkbox);
        row.appendChild(text);
        section.appendChild(row);
      });

      host.appendChild(section);
    });

    const zoom = document.getElementById('toolkit-page-zoom');
    const zoomValue = document.getElementById('toolkit-page-zoom-value');
    if (zoom) {
      const current = tk.getZoom();
      zoom.value = String(current);
      if (zoomValue) zoomValue.textContent = current + '%';
      zoom.addEventListener('input', function () {
        const percent = tk.setZoom(zoom.value);
        if (zoomValue) zoomValue.textContent = percent + '%';
      });
    }
  });
})();
