// AdminContent AI tagger advanced model parameters, custom ONNX upload, and Test Model
Object.assign(AdminContent.prototype, {
    initWDAdvancedControls() {
        if (this.wdAdvancedInit) return;
        this.wdAdvancedInit = true;
        this.wdParamSelects = {};

        const selectIds = [
            'wd-param-input-layout',
            'wd-param-color-space',
            'wd-param-resize-mode',
            'wd-param-interpolation',
            'wd-param-normalization',
            'wd-param-output-activation',
        ];
        selectIds.forEach((id) => {
            const el = document.getElementById(id);
            if (!el) return;
            const paramName = id.replace('wd-param-', '').replace(/-/g, '_');
            this.wdParamSelects[paramName] = new CustomSelect(el);
            el.addEventListener('change', () => this._updateCustomNormRow());
        });

        document.querySelectorAll('.wd-param-reset-btn').forEach((btn) => {
            btn.addEventListener('click', () => this.resetSingleWDParam(btn.dataset.param));
        });
        const resetAllBtn = document.getElementById('wd-reset-model-defaults-btn');
        if (resetAllBtn) resetAllBtn.addEventListener('click', () => this.resetAllWDParams());

        const testBtn = document.getElementById('test-ai-tagger-btn');
        if (testBtn) testBtn.addEventListener('click', () => this.testAITaggerModel());

        // Custom model upload drop zone
        const area = document.getElementById('wd-custom-model-upload-area');
        const input = document.getElementById('wd-custom-model-files');
        if (area && input) {
            area.addEventListener('click', (e) => { if (e.target !== input) input.click(); });
            area.addEventListener('keydown', (e) => {
                if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); input.click(); }
            });
            area.addEventListener('dragover', (e) => { e.preventDefault(); area.classList.add('border-primary'); });
            area.addEventListener('dragleave', () => area.classList.remove('border-primary'));
            area.addEventListener('drop', (e) => {
                e.preventDefault();
                area.classList.remove('border-primary');
                this.addCustomModelFiles(e.dataTransfer?.files);
            });
            input.addEventListener('change', () => {
                this.addCustomModelFiles(input.files);
                input.value = '';
            });
        }
        const uploadBtn = document.getElementById('wd-upload-custom-model-btn');
        if (uploadBtn) uploadBtn.addEventListener('click', () => this.uploadCustomModel());
        this._customModelFiles = [];
    },

    _updateCustomNormRow() {
        const normSelect = this.wdParamSelects ? this.wdParamSelects['normalization'] : null;
        const mode = normSelect ? normSelect.getValue() : 'none_255';
        const row = document.getElementById('wd-custom-norm-row');
        if (row) row.style.display = mode === 'custom' ? '' : 'none';
    },

    _getSelectedModelMeta() {
        const modelSelect = document.getElementById('wd-model-select');
        const modelId = (this.wdModelSelect ? this.wdModelSelect.getValue() : '') ||
            (modelSelect ? modelSelect.dataset.value : '') || '';
        const isExternal = this._isExternalEnabled();
        const map = isExternal ? this.wdExternalModelsMap : this.wdLocalModelsMap;
        if (!map) return null;
        return map.get(modelId) || null;
    },

    _setParamField(paramName, value) {
        const numericIds = {
            batch_size: 'wd-param-batch-size',
            temperature: 'wd-param-temperature',
            input_size: 'wd-param-input-size',
            output_index: 'wd-param-output-index',
        };
        if (numericIds[paramName]) {
            const el = document.getElementById(numericIds[paramName]);
            if (el && value !== undefined && value !== null) el.value = value;
            return;
        }
        if (this.wdParamSelects && this.wdParamSelects[paramName]) {
            if (value) this.wdParamSelects[paramName].setValue(String(value), false);
            return;
        }
        if (paramName === 'norm_mean' || paramName === 'norm_std') {
            const prefix = paramName === 'norm_mean' ? 'wd-param-norm-mean-' : 'wd-param-norm-std-';
            const values = Array.isArray(value) ? value : [0.5, 0.5, 0.5];
            for (let i = 0; i < 3; i++) {
                const el = document.getElementById(prefix + i);
                if (el && values[i] !== undefined) el.value = values[i];
            }
        }
    },

    populateWDAdvancedParams(config, fixedBatchOne = false) {
        if (!config) return;
        const fields = [
            'batch_size', 'temperature', 'input_size', 'input_layout', 'color_space',
            'resize_mode', 'interpolation', 'normalization', 'output_mean', 'output_activation', 'output_index',
        ];
        ['batch_size', 'temperature', 'input_size', 'input_layout', 'color_space', 'resize_mode',
            'interpolation', 'normalization', 'norm_mean', 'norm_std', 'output_activation', 'output_index'
        ].forEach((param) => this._setParamField(param, config[param]));
        const fixedHint = document.getElementById('wd-fixed-batch-hint');
        if (fixedHint) fixedHint.style.display = fixedBatchOne ? '' : 'none';
        const batchInput = document.getElementById('wd-param-batch-size');
        if (batchInput) batchInput.disabled = Boolean(fixedBatchOne);
        this._updateCustomNormRow();
    },

    async onWDModelSelectionChange(modelId) {
        const meta = this._getSelectedModelMeta();
        if (!meta) return;
        this.populateWDAdvancedParams(meta.effective_config || meta.default_config, Boolean(meta.fixed_batch_one));
        if (!this._isExternalEnabled()) {
            await this.updateWDModelActionBtn(modelId);
        }
    },

    resetSingleWDParam(paramName) {
        const meta = this._getSelectedModelMeta();
        const config = meta ? (meta.default_config || meta.effective_config) : null;
        if (!config || !paramName) return;
        this._setParamField(paramName, config[paramName]);
        this._updateCustomNormRow();
    },

    resetAllWDParams() {
        const meta = this._getSelectedModelMeta();
        if (!meta) return;
        this.populateWDAdvancedParams(meta.default_config, Boolean(meta.fixed_batch_one));
    },

    collectClampedWDFormValues() {
        const num = (id, min, max, fallback, isFloat = false) => {
            const el = document.getElementById(id);
            let value = isFloat ? parseFloat(el?.value) : parseInt(el?.value, 10);
            if (isNaN(value)) value = fallback;
            return isFloat ? Math.max(min, Math.min(max, value)) : Math.max(min, Math.min(max, Math.round(value)));
        };
        const vec = (prefix, min) => [0, 1, 2].map((index) => {
            const el = document.getElementById(prefix + index);
            let value = parseFloat(el?.value);
            if (isNaN(value)) value = 0.5;
            return Math.max(min, Math.min(10, value));
        });
        const selectValue = (name, fallback) => {
            const select = this.wdParamSelects ? this.wdParamSelects[name] : null;
            return select ? select.getValue() : fallback;
        };
        return {
            batch_size: num('wd-param-batch-size', 1, 64, 1),
            temperature: num('wd-param-temperature', 0.05, 5, 1, true),
            input_size: num('wd-param-input-size', 64, 2048, 448),
            input_layout: selectValue('input_layout', 'nhwc'),
            color_space: selectValue('color_space', 'bgr'),
            resize_mode: selectValue('resize_mode', 'pad_white'),
            interpolation: selectValue('interpolation', 'bicubic'),
            normalization: selectValue('normalization', 'none_255'),
            norm_mean: vec('wd-param-norm-mean-', -10),
            norm_std: vec('wd-param-norm-std-', 0.001),
            output_activation: selectValue('output_activation', 'none'),
            output_index: num('wd-param-output-index', 0, 15, 0),
        };
    },

    addCustomModelFiles(fileList) {
        if (!fileList) return;
        if (!this._customModelFiles) this._customModelFiles = [];
        const allowed = ['.onnx', '.data', '.onnx_data', '.csv', '.json', '.txt', '.pb', '.bin', '.weights'];
        Array.from(fileList).forEach((file) => {
            const lower = (file.name || '').toLowerCase();
            if (!allowed.some((ext) => lower.endsWith(ext))) {
                app.showNotification(window.i18n.t('admin.ai_tagger.unsupported_file_type', { filename: file.name }), 'error');
                return;
            }
            if (!this._customModelFiles.some((f) => f.name.toLowerCase() === lower)) {
                this._customModelFiles.push(file);
            }
        });
        this.renderStagedCustomModelFiles();
    },

    renderStagedCustomModelFiles() {
        const list = document.getElementById('wd-custom-model-file-list');
        if (!list) return;
        list.innerHTML = '';
        (this._customModelFiles || []).forEach((file, index) => {
            const row = document.createElement('li');
            row.className = 'flex items-center justify-between gap-2 bg p-2 border';
            const name = document.createElement('span');
            name.className = 'truncate';
            name.textContent = `${file.name} (${(file.size / (1024 * 1024)).toFixed(1)} MB)`;
            const remove = document.createElement('button');
            remove.type = 'button';
            remove.className = 'btn-danger px-2 py-0.5 text-xs cursor-pointer';
            remove.textContent = '×';
            remove.addEventListener('click', () => {
                this._customModelFiles.splice(index, 1);
                this.renderStagedCustomModelFiles();
            });
            row.appendChild(name);
            row.appendChild(remove);
            list.appendChild(row);
        });
    },

    uploadCustomModel() {
        const files = this._customModelFiles || [];
        if (!files.some((f) => f.name.toLowerCase().endsWith('.onnx')) || !files.some((f) => /\.(csv|json|txt)$/i.test(f.name))) {
            app.showNotification(window.i18n.t('admin.ai_tagger.select_onnx_and_labels_error'), 'error');
            return;
        }
        const btn = document.getElementById('wd-upload-custom-model-btn');
        const statusWrap = document.getElementById('wd-custom-model-upload-status');
        const progress = document.getElementById('wd-custom-model-progress');
        const statusText = document.getElementById('wd-custom-model-status-text');
        const track = document.getElementById('wd-custom-model-progress-track');
        const nameInput = document.getElementById('wd-custom-model-name');
        if (btn) btn.disabled = true;
        if (statusWrap) statusWrap.style.display = 'block';
        if (progress) progress.style.width = '0%';
        if (track) track.setAttribute('aria-valuenow', '0');
        if (statusText) statusText.textContent = window.i18n.t('admin.ai_tagger.uploading_progress', { percent: 0 });

        const formData = new FormData();
        files.forEach((file) => formData.append('files', file, file.name));
        formData.append('name', nameInput ? nameInput.value.trim() : '');

        const xhr = new XMLHttpRequest();
        xhr.open('POST', '/api/ai-tagger/custom-models');
        xhr.upload.addEventListener('progress', (e) => {
            if (!e.lengthComputable) return;
            const pct = Math.min(100, Math.round((e.loaded / e.total) * 100));
            if (progress) progress.style.width = `${pct}%`;
            if (track) track.setAttribute('aria-valuenow', String(pct));
            if (statusText) {
                statusText.textContent = pct >= 100
                    ? window.i18n.t('admin.ai_tagger.validating_model')
                    : window.i18n.t('admin.ai_tagger.uploading_progress', { percent: pct });
            }
        });
        xhr.addEventListener('load', async () => {
            if (btn) btn.disabled = false;
            let data = {};
            try { data = JSON.parse(xhr.responseText || '{}'); } catch (e) { data = {}; }
            if (xhr.status >= 200 && xhr.status < 300 && data.success) {
                if (progress) progress.style.width = '100%';
                const displayName = data.model?.display_name || data.model?.id || '';
                if (statusText) statusText.textContent = window.i18n.t('admin.ai_tagger.custom_model_uploaded', { name: displayName });
                app.showNotification(window.i18n.t('admin.ai_tagger.custom_model_uploaded', { name: displayName }), 'success');
                (data.warnings || []).forEach((warning) => app.showNotification(String(warning), 'warning'));
                this._customModelFiles = [];
                this.renderStagedCustomModelFiles();
                if (nameInput) nameInput.value = '';
                await this.loadAITaggerSettings();
                const newId = data.model?.id;
                if (newId && !this._isExternalEnabled() && this.wdModelSelect && this.wdModelSelect.setValue) {
                    this.wdModelSelect.setValue(newId, false);
                    this.wdLocalModelName = newId;
                    await this.onWDModelSelectionChange(newId);
                }
                setTimeout(() => { if (statusWrap) statusWrap.style.display = 'none'; }, 2000);
            } else {
                const detail = typeof data.detail === 'string' ? window.i18n.t(data.detail) : window.i18n.t('notifications.upload_failed');
                if (statusText) statusText.textContent = detail;
                app.showNotification(detail, 'error');
            }
        });
        xhr.addEventListener('error', () => {
            if (btn) btn.disabled = false;
            const message = window.i18n.t('common.network_error');
            if (statusText) statusText.textContent = message;
            app.showNotification(message, 'error');
        });
        xhr.send(formData);
    },

    async testAITaggerModel() {
        const btn = document.getElementById('test-ai-tagger-btn');
        const resultEl = document.getElementById('wd-model-test-result');
        if (!btn || !resultEl) return;
        const originalText = btn.textContent;
        btn.disabled = true;
        btn.textContent = window.i18n.t('admin.actions.testing');
        resultEl.style.display = 'none';

        const generalEl = document.getElementById('wd-general-threshold');
        const charEl = document.getElementById('wd-character-threshold');
        let blacklistedTags = [];
        const blacklistEl = document.getElementById('wd-blacklisted-tags');
        if (blacklistEl) {
            blacklistedTags = this.app.tagInputHelper.getPlainTextFromDiv(blacklistEl).split(/\s+/).filter(Boolean);
        }
        const blacklistedCategories = [];
        document.querySelectorAll('.wd-category-btn').forEach((catBtn) => {
            if (catBtn.classList.contains('bg-danger') && catBtn.dataset.category) {
                blacklistedCategories.push(catBtn.dataset.category);
            }
        });
        const isExternal = this._isExternalEnabled();
        const externalPayload = this.collectExternalFormValues();
        const body = {
            model_name: isExternal
                ? (externalPayload.provider === 'blombooru_tagger' ? externalPayload.model_name : externalPayload.provider)
                : ((this.wdModelSelect ? this.wdModelSelect.getValue() : '') || this.wdLocalModelName || 'pixai-tagger-v1.0'),
            general_threshold: parseFloat(generalEl?.value || '0.35'),
            character_threshold: parseFloat(charEl?.value || '0.85'),
            hide_rating_tags: true,
            character_tags_first: true,
            blacklisted_tags: blacklistedTags,
            blacklisted_categories: blacklistedCategories,
            inference_config: this.collectClampedWDFormValues(),
            external: externalPayload,
        };
        try {
            const res = await fetch('/api/ai-tagger/test', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify(body),
            });
            const data = await res.json().catch(() => ({}));
            if (!res.ok) {
                const detail = typeof data.detail === 'string' ? window.i18n.t(data.detail) : (data.detail || 'Test failed');
                throw new Error(detail);
            }
            this.renderWDTestResult(data, null);
        } catch (e) {
            this.renderWDTestResult(null, e.message);
        } finally {
            btn.disabled = false;
            btn.textContent = originalText;
        }
    },

    renderWDTestResult(data, errorMessage) {
        const resultEl = document.getElementById('wd-model-test-result');
        if (!resultEl) return;
        resultEl.style.display = '';
        if (errorMessage) {
            resultEl.innerHTML = `<div class="bg-danger p-3 tag-text"><strong>${escapeHtml(window.i18n.t('common.error'))}:</strong> ${escapeHtml(errorMessage)}</div>`;
            return;
        }
        const title = window.i18n.t('admin.ai_tagger.test_result_title');
        const tags = Array.isArray(data.tags) ? data.tags : [];
        const rawTags = Array.isArray(data.top_raw_tags) ? data.top_raw_tags : [];
        const meta = [];
        if (data.model_used) meta.push(escapeHtml(String(data.model_used)));
        if (data.inference_time_ms != null) meta.push(`${Number(data.inference_time_ms).toFixed(1)} ms`);
        if (data.resolved_activation) meta.push(`activation: ${escapeHtml(String(data.resolved_activation))}`);
        const renderTag = (tag) => {
            const conf = tag.confidence != null ? ` ${(Number(tag.confidence) * 100).toFixed(1)}%` : '';
            return `<span class="inline-flex items-center gap-1 px-2 py-1 border bg text-[11px] mr-1 mb-1">${escapeHtml(tag.name || '')}<span class="text-secondary">${conf}</span></span>`;
        };
        const tagsHtml = tags.length
            ? tags.map(renderTag).join('')
            : `<p class="text-secondary">${escapeHtml(window.i18n.t('admin.ai_tagger.test_no_tags'))}</p>`;
        const rawHtml = rawTags.length
            ? `<div><p class="font-bold mb-1">${escapeHtml(window.i18n.t('admin.ai_tagger.test_top_raw_tags'))}</p><div>${rawTags.slice(0, 10).map(renderTag).join('')}</div></div>`
            : '';
        const warnings = Array.isArray(data.warnings) && data.warnings.length
            ? `<div class="text-warning">${data.warnings.map((w) => escapeHtml(String(w))).join('<br>')}</div>` : '';
        resultEl.innerHTML = `
            <div class="flex flex-wrap items-center justify-between gap-2">
                <h4 class="font-bold">${escapeHtml(title)}</h4>
                <span class="text-secondary">${meta.join(' · ')}</span>
            </div>
            <div>${tagsHtml}</div>
            ${rawHtml}
            ${warnings}
        `;
    },
});
