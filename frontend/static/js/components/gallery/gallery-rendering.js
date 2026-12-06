// BaseGallery popular tags sidebar and gallery/album card rendering

// Tiles are square but the picture inside is contained, and `.loaded` swaps the
// img to width/height:auto afterwards. Derive the visible picture box from the
// natural size so placement never depends on that class landing first.
function galleryPictureBox(img) {
    const box = img.getBoundingClientRect();
    const naturalWidth = img.naturalWidth || 0;
    const naturalHeight = img.naturalHeight || 0;
    if (!naturalWidth || !naturalHeight || !box.width || !box.height) return box;
    if (getComputedStyle(img).objectFit !== 'contain') return box;
    const scale = Math.min(box.width / naturalWidth, box.height / naturalHeight);
    const width = naturalWidth * scale;
    const height = naturalHeight * scale;
    const left = box.left + (box.width - width) / 2;
    const top = box.top + (box.height - height) / 2;
    return { left, top, width, height, right: left + width, bottom: top + height };
}

function layoutZoom(el) {
    const width = el.offsetWidth;
    return width > 0 ? el.getBoundingClientRect().width / width : 1;
}

function positionGalleryOverlays(item) {
    const img = item.querySelector('img');
    if (!img) return;
    const picture = galleryPictureBox(img);
    if (!picture.width || !picture.height) return;
    const itemRect = item.getBoundingClientRect();
    const zoom = layoutZoom(item);
    const indicator = item.querySelector('.select-indicator');
    if (indicator) {
        indicator.style.top = Math.max(0, Math.round((picture.top - itemRect.top) / zoom + 8)) + 'px';
        indicator.style.left = Math.max(0, Math.round((picture.left - itemRect.left) / zoom + 8)) + 'px';
    }
    const badge = item.querySelector('.bbtp-child-badge');
    if (badge) {
        badge.style.right = Math.max(0, Math.round((itemRect.right - picture.right) / zoom + 6)) + 'px';
        badge.style.bottom = Math.max(0, Math.round((itemRect.bottom - picture.bottom) / zoom + 6)) + 'px';
    }
    const stars = item.querySelector('.star-rating');
    if (stars) {
        stars.style.left = Math.round((picture.left - itemRect.left) / zoom + picture.width / (2 * zoom)) + 'px';
        stars.style.transform = 'translateX(-50%)';
        stars.style.bottom = Math.max(0, Math.round((itemRect.bottom - picture.bottom) / zoom + 6)) + 'px';
    }
}
window.positionGalleryOverlays = positionGalleryOverlays;

// Selected ids plus the children of any selected parent, for bulk actions that
// should cover a whole hierarchy.
window.expandMediaIdsWithChildren = async function (ids) {
    const selected = (ids || []).map(Number).filter((id) => Number.isFinite(id) && id > 0);
    if (selected.length === 0) return [];
    const seen = new Set(selected);
    const expanded = [...selected];
    let parents = selected;
    try {
        const response = await fetch('/api/media/batch', {
            method: 'POST',
            credentials: 'include',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ ids: selected })
        });
        if (response.ok) {
            const data = await response.json();
            parents = (data.items || [])
                .filter((item) => Number(item.child_count) > 0)
                .map((item) => item.id);
        }
    } catch (e) {
        // Keep the original selection if the batch lookup fails.
    }
    if (parents.length > 0) {
        try {
            const response = await fetch(`/api/media/children?ids=${parents.join(',')}`, { credentials: 'include' });
            if (!response.ok) throw new Error(`children lookup failed: ${response.status}`);
            const data = await response.json();
            for (const child of (data.items || [])) {
                if (!child) continue;
                const childId = Number(child.id);
                if (!Number.isFinite(childId) || childId <= 0 || seen.has(childId)) continue;
                seen.add(childId);
                expanded.push(childId);
            }
        } catch (e) {
            console.warn('[bulk action] batched child lookup failed, falling back to per-id lookup', e);
            for (const id of parents) {
                try {
                    const response = await fetch(`/api/media/${id}`, { credentials: 'include' });
                    if (!response.ok) continue;
                    const data = await response.json();
                    for (const child of (data.hierarchy || [])) {
                        if (!child || child.parent_id !== id || seen.has(child.id)) continue;
                        seen.add(child.id);
                        expanded.push(child.id);
                    }
                } catch (fallbackError) {
                    console.warn('[bulk action] child lookup failed', id, fallbackError);
                }
            }
        }
    }
    return expanded;
};

let galleryOverlayResizeFrame = null;
window.addEventListener('resize', () => {
    if (galleryOverlayResizeFrame) return;
    galleryOverlayResizeFrame = requestAnimationFrame(() => {
        galleryOverlayResizeFrame = null;
        document.querySelectorAll('.gallery-item').forEach(positionGalleryOverlays);
    });
}, { passive: true });

// Late layout changes can move the picture after `.loaded`; re-measure whenever
// the image box changes and let go of images that have left the DOM.
const galleryOverlayObserver = typeof ResizeObserver !== 'undefined'
    ? new ResizeObserver((entries) => {
        entries.forEach((entry) => {
            const img = entry.target;
            const item = img.isConnected ? img.closest('.gallery-item') : null;
            if (!item) {
                galleryOverlayObserver.unobserve(img);
                return;
            }
            positionGalleryOverlays(item);
        });
    })
    : null;

window.addEventListener('load', () => {
    document.querySelectorAll('.gallery-item').forEach(positionGalleryOverlays);
});

Object.assign(BaseGallery.prototype, {
    // ==================== Popular Tags ====================

    processTagCounts(items) {
        items.forEach(item => {
            if (item.tags && Array.isArray(item.tags)) {
                item.tags.forEach(tag => {
                    const currentCount = this.tagCounts.get(tag.name) || { count: 0, category: tag.category };
                    this.tagCounts.set(tag.name, {
                        count: currentCount.count + 1,
                        category: tag.category
                    });
                });
            }
        });
    },

    renderPopularTags(tags = null) {
        if (!this.elements.popularTags) return;

        let sortedTags;

        if (tags) {
            // Handle both array of objects and array of [name, data] tuples
            if (Array.isArray(tags) && tags.length > 0) {
                if (Array.isArray(tags[0])) {
                    // Already in tuple format: [[name, {count, category}], ...]
                    sortedTags = tags;
                } else {
                    // Object format: [{name, count/post_count, category}, ...]
                    sortedTags = tags.map(t => [
                        t.name,
                        { count: t.count || t.post_count || 0, category: t.category || 'general' }
                    ]);
                }
            } else {
                sortedTags = [];
            }
        } else {
            sortedTags = Array.from(this.tagCounts.entries())
                .sort((a, b) => b[1].count - a[1].count)
                .slice(0, this.popularTagsLimit || 20);
        }

        if (sortedTags.length === 0) {
            this.elements.popularTags.innerHTML = `<p class="text-secondary">${window.i18n.t('gallery.no_tags_found')}</p>`;
            return;
        }

        const currentParams = new URLSearchParams(window.location.search);
        const currentQuery = currentParams.get('q') || '';
        const currentTags = currentQuery.split(/\s+/).filter(t => t.length > 0);

        this.elements.popularTags.innerHTML = sortedTags.map(([tagName, data]) => {
            const isInQuery = currentTags.includes(tagName);
            const newQuery = isInQuery ? currentQuery :
                (currentQuery ? `${currentQuery} ${tagName}` : tagName);

            const params = new URLSearchParams(window.location.search);
            params.set('q', newQuery);
            params.delete('page');

            return `
                <div class="${isInQuery ? 'popular-tag-item opacity-50' : 'popular-tag-item'}">
                    <a href="/?${params.toString()}" class="popular-tag-name tag ${data.category || 'general'} tag-text" 
                       ${isInQuery ? 'style="pointer-events: none;"' : ''}>
                        ${escapeHtml(tagName)}
                        <span class="popular-tag-count">${data.count}</span>
                    </a>
                </div>
            `;
        }).join('');
    },

    // ==================== Related Tags / Tags Section ====================

    async refreshTagsSection() {
        const urlParams = new URLSearchParams(window.location.search);
        const searchQuery = (urlParams.get('q') || '').trim();
        const useRelated = (this.popularTagsMode === 'search_related') && searchQuery !== '';

        // Update the section title dynamically
        const titleEl = document.getElementById('popular-tags-title');
        if (titleEl) {
            titleEl.textContent = useRelated
                ? window.i18n.t('gallery.related_tags')
                : window.i18n.t('gallery.popular_tags');
        }

        if (useRelated) {
            await this._fetchRelatedTags(searchQuery);
        } else {
            this.renderPopularTags();
        }
    },

    async _fetchRelatedTags(query) {
        if (!this.elements.popularTags) return;

        this.elements.popularTags.innerHTML =
            `<p class="text-secondary">${window.i18n.t('common.loading')}</p>`;

        try {
            const params = new URLSearchParams({
                q: query,
                limit: this.popularTagsLimit || 20,
            });
            if (this.currentRating) {
                params.set('rating', this.currentRating);
            }
            if (this.selectedCustomFilters && this.selectedCustomFilters.size > 0) {
                this.selectedCustomFilters.forEach(cf => params.append('custom_filter', cf));
            }
            const res = await fetch(`/api/tags/search-related?${params.toString()}`, {
                credentials: 'include'
            });
            if (!res.ok) throw new Error(`HTTP ${res.status}`);
            const data = await res.json();
            this.renderPopularTags(data);
        } catch (err) {
            console.error('Error fetching related tags:', err);
            // Fallback to current-page tags
            this.renderPopularTags();
        }
    },

    // ==================== Gallery Item Creation ====================

    createAlbumCard(album) {
        const thumbnails = album.thumbnail_paths || [];
        const ratings = album.thumbnail_ratings || [];
        const shouldBlur = window.shouldBlurExplicit();
        let thumbnailHTML;

        if (thumbnails.length >= 4) {
            thumbnailHTML = `
                <div class="relative aspect-square overflow-hidden w-full">
                    <div class="grid grid-cols-2 gap-0.5 w-full h-full">
                        ${thumbnails.slice(0, 4).map((thumb, idx) => {
                const isExplicit = ratings[idx] === 'explicit' && shouldBlur;
                return `
                            <div class="relative overflow-hidden w-full h-full aspect-square ${isExplicit ? 'album-thumb-blur' : ''}">
                                <img src="${escapeAttr(thumb)}" class="absolute inset-0 w-full h-full object-cover" loading="lazy" 
                                    onerror="this.src='/static/images/no-thumbnail.png'">
                            </div>
                            `;
            }).join('')}
                    </div>
                </div>
            `;
        } else if (thumbnails.length > 0) {
            const isExplicit = ratings[0] === 'explicit' && shouldBlur;
            thumbnailHTML = `
                <div class="relative aspect-square overflow-hidden w-full ${isExplicit ? 'album-thumb-blur' : ''}">
                    <img src="${escapeAttr(thumbnails[0])}" class="absolute inset-0 w-full h-full object-cover" loading="lazy" 
                        onerror="this.src='/static/images/no-thumbnail.png'">
                </div>
            `;
        } else {
            thumbnailHTML = `
                <div class="relative aspect-square surface-light flex items-center justify-center overflow-hidden w-full">
                    <img src="/static/images/no-thumbnail.png" class="absolute inset-0 w-full h-full object-cover" loading="lazy">
                </div>
            `;
        }

        return `
            <a href="/album/${album.id}" data-id="${album.id}" class="album-card block surface border hover:border-primary focus:border-primary focus:outline-none transition-colors">
                ${thumbnailHTML}
                <div class="p-2 border-t">
                    <div class="text-xs font-bold truncate mb-1">${escapeHtml(album.name)}</div>
                    <div class="flex justify-between items-center text-xs text-secondary">
                        <span>${window.i18n.t('common.items_count', { count: album.media_count || 0 })}</span>
                        <span>${escapeHtml((album.rating || '').charAt(0).toUpperCase())}</span>
                    </div>
                </div>
            </a>
        `;
    },

    createGalleryItem(media, options = {}) {
        const {
            checkboxClass = 'checkbox',
            preserveQueryParams = true,
            linkUrl = null
        } = options;

        const item = document.createElement('div');
        item.className = `gallery-item ${media.file_type}`;
        if (media.parent_id) item.classList.add('child-item');
        if (media.has_children) item.classList.add('parent-item');
        item.dataset.id = media.id;
        item.dataset.rating = media.rating;
        item.dataset.parentId = media.parent_id ? String(media.parent_id) : '';
        item.dataset.childCount = media.child_count === undefined || media.child_count === null
            ? ''
            : String(Number(media.child_count) || 0);

        // Hidden checkbox
        let checkbox = null;
        let indicator = null;

        if (app.isAdminMode) {
            checkbox = document.createElement('input');
            checkbox.type = 'checkbox';
            checkbox.className = `select-checkbox ${checkboxClass}`;
            checkbox.dataset.id = media.id;
            checkbox.tabIndex = -1; // Not focusable

            // Custom visual indicator (the clickable circle)
            indicator = document.createElement('div');
            indicator.className = 'select-indicator primary-text';
            indicator.innerHTML = window.Icons.check({ size: 24 });

            if (this.selectedItems.has(media.id)) {
                checkbox.checked = true;
                item.classList.add('selected');
            }

            indicator.addEventListener('click', (e) => {
                if (document.body.classList.contains('reorder-active-mode')) return;
                e.preventDefault();
                e.stopPropagation();
                this.toggleItemSelection(item, media.id, e);
            });
        }

        // ==================== Drag Selection Events ====================

        // Start drag on mousedown
        if (app.isAdminMode) {
            item.addEventListener('mousedown', (e) => {
                if (document.body.classList.contains('reorder-active-mode')) return;
                if (e.button === 0) {
                    if (this.isSelectionMode) {
                        e.preventDefault();
                        this.handleMouseDown(item, media.id);
                    }
                }
            });
        }

        // Continue drag on mouseenter
        item.addEventListener('mouseenter', (e) => {
            if (this.dragStartItem) {
                this.handleDragEnter(item, media.id);
            }
        });

        // Image
        const img = document.createElement('img');
        img.classList.add('transition-colors');
        img.alt = media.filename;
        img.loading = 'lazy';
        img.draggable = false;

        const markLoaded = () => {
            requestAnimationFrame(() => {
                requestAnimationFrame(() => {
                    img.classList.add('loaded');
                    positionGalleryOverlays(item);
                });
            });
        };

        img.onload = () => {
            if (img.decode) {
                img.decode().then(markLoaded).catch(markLoaded);
            } else {
                markLoaded();
            }
        };

        let triedJpegFallback = false;
        img.onerror = () => {
            // Thumbnails are AVIF now; older browsers get a rendered JPEG
            // variant instead of a broken tile.
            if (!triedJpegFallback && img.src.includes('/api/media/')) {
                triedJpegFallback = true;
                img.src = `/api/media/${media.id}/thumbnail?format=jpeg&size=400${media.hash ? '&v=' + media.hash : ''}`;
                return;
            }
            img.classList.add('loaded');
            positionGalleryOverlays(item);
            img.src = '/static/images/no-thumbnail.png';
        };

        img.src = `/api/media/${media.id}/thumbnail${media.hash ? '?v=' + media.hash : ''}`;

        if (img.complete && img.naturalWidth > 0) {
            markLoaded();
        }

        // Link
        const link = document.createElement('a');
        const basePath = linkUrl || `/media/${media.id}`;
        if (preserveQueryParams) {
            const params = new URLSearchParams(window.location.search);
            if (this.currentSort === 'manual' && !params.has('fallback_sort')) {
                this.appendSortParams(params);
            }
            const queryString = params.toString();
            link.href = `${basePath}${queryString ? '?' + queryString : ''}`;
        } else {
            link.href = basePath;
        }

        const blurWrapperOrImg = window.wrapBlurThumbnail(img, media, item);
        link.appendChild(blurWrapperOrImg);

        const targetContainer = (blurWrapperOrImg === img) ? link : blurWrapperOrImg;
        if (window.setupGifPreview) {
            window.setupGifPreview(item, media, targetContainer, img, this.loadedGifs);
        }

        link.addEventListener('click', (e) => {
            if (app.isAdminMode && this.isSelectionMode) {
                e.preventDefault();
                this.toggleItemSelection(item, media.id, e);
            }
        });

        // ==================== Long Press for Mobile ====================
        let longPressTimer = null;
        let longPressTriggered = false;
        const LONG_PRESS_DURATION = 350; // ms

        const startLongPress = (e) => {
            if (document.body.classList.contains('reorder-active-mode')) return;
            longPressTriggered = false;
            item.classList.add('long-pressing');

            longPressTimer = setTimeout(() => {
                longPressTriggered = true;
                item.classList.remove('long-pressing');
                this.toggleItemSelection(item, media.id);

                if (navigator.vibrate) {
                    navigator.vibrate(50);
                }
            }, LONG_PRESS_DURATION);
        };

        const cancelLongPress = () => {
            if (longPressTimer) {
                clearTimeout(longPressTimer);
                longPressTimer = null;
            }
            item.classList.remove('long-pressing');
        };

        const endLongPress = (e) => {
            cancelLongPress();

            if (longPressTriggered) {
                e.preventDefault();
                e.stopPropagation();
                longPressTriggered = false;
            }
        };

        if (app.isAdminMode) {
            item.addEventListener('touchstart', startLongPress, { passive: true });
            item.addEventListener('touchend', endLongPress);
            item.addEventListener('touchcancel', cancelLongPress);
            item.addEventListener('touchmove', cancelLongPress, { passive: true });

            item.addEventListener('contextmenu', (e) => {
                if (longPressTriggered) {
                    e.preventDefault();
                }
            });
        }

        // Tooltip
        if (this.tooltipHelper && media.tags && media.tags.length > 0) {
            const isPrimaryTouch = window.matchMedia('(pointer: coarse)').matches;

            if (!isPrimaryTouch) {
                this.tooltipHelper.addToElement(item, media.tags);
            }
        }

        if (checkbox) item.appendChild(checkbox);
        if (indicator) item.appendChild(indicator);
        item.appendChild(link);
        item.appendChild(this.buildStars(media));

        if (media.is_shared) {
            const shareIcon = document.createElement('div');
            shareIcon.className = 'share-icon w-6 h-6 flex items-center justify-center p-0';
            shareIcon.innerHTML = window.Icons.share({ size: 12 });
            item.appendChild(shareIcon);
        }

        // Keep the selection ring and toolkit badges inside the visible picture.
        if (indicator) {
            if (img.complete) {
                requestAnimationFrame(() => positionGalleryOverlays(item));
            } else {
                img.addEventListener('load', () => positionGalleryOverlays(item), { once: true });
            }
        }
        if (galleryOverlayObserver) galleryOverlayObserver.observe(img);

        return item;
    },

    buildStars(media) {
        const wrap = document.createElement('div');
        wrap.className = 'star-rating';
        for (let i = 1; i <= 5; i++) {
            const btn = document.createElement('button');
            btn.type = 'button';
            btn.className = 'star';
            btn.dataset.value = String(i);
            btn.textContent = '★';
            btn.setAttribute('aria-label', i + ' stars');
            wrap.appendChild(btn);
        }
        if (window.StarRating) {
            window.StarRating.attach(wrap, {
                value: media.star_rating,
                readOnly: !app.isAdminMode,
                onChange: async (value) => {
                    await app.apiCall('/api/media/' + media.id, {
                        method: 'PATCH',
                        body: JSON.stringify({ star_rating: value })
                    });
                    media.star_rating = value;
                },
                onError: (err) => app.showNotification(err.message || 'Failed to save rating', 'error')
            });
        }
        return wrap;
    },
});
