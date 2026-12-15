// AdminContent AI tagger (WD Tagger) and near-duplicate settings/backfill
Object.assign(AdminContent.prototype, {
    initWDExternalControls() {
        if (!this.wdExternalModelsMap) this.wdExternalModelsMap = new Map();
        if (!this.wdLocalModelsMap) this.wdLocalModelsMap = new Map();

        const providerEl = document.getElementById('wd-external-provider');
        if (providerEl && !this.wdExternalProviderSelect) {
            this.wdExternalProviderSelect = new CustomSelect(providerEl);
            providerEl.addEventListener('change', () => this.updateExternalModeUI());
        }

        const formatEl = document.getElementById('wd-external-request-format');
        if (formatEl && !this.wdExternalFormatSelect) {
            this.wdExternalFormatSelect = new CustomSelect(formatEl);
            formatEl.addEventListener('change', () => this._updateExternalGenericFormatUI());
        }

        if (!this.wdExternalEventsBound) {
            this.wdExternalEventsBound = true;
            const enabledEl = document.getElementById('wd-external-enabled');
            if (enabledEl) {
                enabledEl.addEventListener('change', () => this.updateExternalModeUI());
            }
            const testConnBtn = document.getElementById('wd-external-test-btn');
            if (testConnBtn) {
                testConnBtn.addEventListener('click', () => this.testExternalConnection());
            }
            const modelSelectEl = document.getElementById('wd-model-select');
            if (modelSelectEl && !this.wdModelSelectChangeBound) {
                this.wdModelSelectChangeBound = true;
                modelSelectEl.addEventListener('change', (e) => {
                    const val = e.detail?.value || (this.wdModelSelect ? this.wdModelSelect.getValue() : '');
                    if (this._isExternalEnabled()) {
                        this.wdExternalModelName = val || '';
                    } else {
                        this.wdLocalModelName = val || '';
                    }
                    if (typeof this.onWDModelSelectionChange === 'function') {
                        this.onWDModelSelectionChange(val);
                    } else {
                        this.updateWDModelActionBtn(val);
                    }
                });
            }
        }
    },

    _isExternalEnabled() {
        const el = document.getElementById('wd-external-enabled');
        return Boolean(el && el.checked);
    },

    _getExternalProvider() {
        return this.wdExternalProviderSelect ? this.wdExternalProviderSelect.getValue() : 'blombooru_tagger';
    },

    _updateExternalGenericFormatUI() {
        const fmt = this.wdExternalFormatSelect ? this.wdExternalFormatSelect.getValue() : 'multipart';
        const uriRow = document.getElementById('wd-external-base64-uri-row');
        if (uriRow) uriRow.style.display = fmt === 'json_base64' ? 'block' : 'none';
    },

    _rebuildWDModelSelect(modelsMap, preferredModel) {
        const modelsList = Array.from(modelsMap.values());
        const dropdown = document.getElementById('wd-model-dropdown');
        if (dropdown) {
            dropdown.innerHTML = '';
            modelsList.forEach(model => {
                const opt = document.createElement('div');
                opt.className = 'custom-select-option px-3 py-2 cursor-pointer hover:surface text-xs';
                opt.dataset.value = model.id;
                opt.textContent = model.display_name || model.id;
                dropdown.appendChild(opt);
            });
        }

        const modelSelectEl = document.getElementById('wd-model-select');
        if (!modelSelectEl) return;
        if (this.wdModelSelect) this.wdModelSelect.destroy();
        this.wdModelSelect = new CustomSelect(modelSelectEl);
        if (preferredModel && modelsMap.has(preferredModel)) {
            this.wdModelSelect.setValue(preferredModel, false);
        } else if (modelsList.length > 0) {
            this.wdModelSelect.setValue(modelsList[0].id, false);
            if (this._isExternalEnabled()) {
                this.wdExternalModelName = modelsList[0].id;
            } else {
                this.wdLocalModelName = modelsList[0].id;
            }
        } else {
            const valueEl = modelSelectEl.querySelector('.custom-select-value');
            if (valueEl) valueEl.textContent = preferredModel || '';
            modelSelectEl.dataset.value = preferredModel || '';
        }
    },

    async updateExternalModeUI() {
        const isExternal = this._isExternalEnabled();
        const provider = this._getExternalProvider();
        const supportsModels = !isExternal || provider === 'blombooru_tagger';

        const panel = document.getElementById('wd-external-panel');
        if (panel) panel.style.display = isExternal ? 'block' : 'none';

        const genericOpts = document.getElementById('wd-external-generic-options');
        if (genericOpts) genericOpts.style.display = (isExternal && provider === 'generic') ? 'block' : 'none';
        this._updateExternalGenericFormatUI();

        const offlineNotice = document.getElementById('wd-external-offline-notice');
        if (offlineNotice) {
            const showOffline = isExternal && provider === 'blombooru_tagger' && Boolean(this.wdExternalOffline);
            offlineNotice.style.display = showOffline ? 'block' : 'none';
        }

        const modelField = document.getElementById('wd-model-field');
        if (modelField) modelField.style.display = supportsModels ? '' : 'none';

        const actionBtn = document.getElementById('wd-model-action-btn');
        if (actionBtn && (isExternal || !supportsModels)) {
            actionBtn.style.display = 'none';
            this.wdModelActionState = null;
        }

        if (!supportsModels) {
            return;
        }

        const isExternalSource = isExternal && provider === 'blombooru_tagger';
        const targetMap = isExternalSource ? this.wdExternalModelsMap : this.wdLocalModelsMap;
        const preferred = isExternalSource ? this.wdExternalModelName : this.wdLocalModelName;
        this._rebuildWDModelSelect(targetMap, preferred);

        const activeModel = this.wdModelSelect ? this.wdModelSelect.getValue() : preferred;
        if (activeModel) {
            if (typeof this.onWDModelSelectionChange === 'function') {
                await this.onWDModelSelectionChange(activeModel);
            } else if (!isExternal) {
                await this.updateWDModelActionBtn(activeModel);
            }
        }
    },

    populateExternalSettings(data) {
        if (!this.wdExternalModelsMap) this.wdExternalModelsMap = new Map();
        if (!this.wdLocalModelsMap) this.wdLocalModelsMap = new Map();
        const ext = data.external || {};
        const enabledEl = document.getElementById('wd-external-enabled');
        if (enabledEl) enabledEl.checked = Boolean(ext.enabled);

        if (this.wdExternalProviderSelect && ext.provider) {
            this.wdExternalProviderSelect.setValue(ext.provider, false);
        }

        const setValue = (id, value) => {
            const el = document.getElementById(id);
            if (el && value !== undefined && value !== null) el.value = value;
        };
        setValue('wd-external-url', ext.url || '');
        setValue('wd-external-api-key', ext.api_key || '');
        setValue('wd-external-timeout', ext.timeout_seconds != null ? ext.timeout_seconds : 60);
        setValue('wd-external-image-field', ext.image_field || 'file');
        setValue('wd-external-auth-header', ext.auth_header || 'Authorization');
        setValue('wd-external-auth-prefix', ext.auth_prefix !== undefined ? ext.auth_prefix : 'Bearer');

        if (this.wdExternalFormatSelect && ext.request_format) {
            this.wdExternalFormatSelect.setValue(ext.request_format, false);
        }

        const dataUriEl = document.getElementById('wd-external-base64-data-uri');
        if (dataUriEl) dataUriEl.checked = Boolean(ext.base64_data_uri);
        const fallbackEl = document.getElementById('wd-external-fallback');
        if (fallbackEl) fallbackEl.checked = Boolean(ext.fallback_to_local);

        this.wdExternalModelName = ext.model_name || '';
        this.wdExternalOffline = Boolean(data.external_offline);

        this.wdExternalModelsMap.clear();
        const extModels = Array.isArray(data.external_models) ? data.external_models : [];
        extModels.forEach(m => {
            if (m && m.id) this.wdExternalModelsMap.set(m.id, m);
        });
    },

    collectExternalFormValues() {
        const isExternal = this._isExternalEnabled();
        const provider = this._getExternalProvider();
        const val = (id, fallback = '') => {
            const el = document.getElementById(id);
            return el ? el.value : fallback;
        };
        const checked = (id) => Boolean(document.getElementById(id)?.checked);
        const selectedModel = isExternal && provider === 'blombooru_tagger'
            ? ((this.wdModelSelect ? this.wdModelSelect.getValue() : '') || this.wdExternalModelName || '')
            : (this.wdExternalModelName || '');
        const timeoutRaw = parseInt(val('wd-external-timeout', '60'), 10);
        return {
            enabled: isExternal,
            provider,
            url: val('wd-external-url').trim(),
            api_key: val('wd-external-api-key'),
            auth_header: val('wd-external-auth-header').trim() || 'Authorization',
            auth_prefix: val('wd-external-auth-prefix', 'Bearer').trim(),
            request_format: this.wdExternalFormatSelect ? this.wdExternalFormatSelect.getValue() : 'multipart',
            image_field: val('wd-external-image-field').trim() || 'file',
            base64_data_uri: checked('wd-external-base64-data-uri'),
            model_name: selectedModel,
            timeout_seconds: isNaN(timeoutRaw) ? 60 : Math.max(5, Math.min(600, timeoutRaw)),
            fallback_to_local: checked('wd-external-fallback')
        };
    },

    async testExternalConnection() {
        const btn = document.getElementById('wd-external-test-btn');
        const statusEl = document.getElementById('wd-external-test-status');
        if (!btn || !statusEl) return;

        const extPayload = this.collectExternalFormValues();
        const origText = btn.textContent;
        btn.disabled = true;
        btn.textContent = window.i18n.t('admin.actions.testing');

        try {
            const res = await fetch('/api/ai-tagger/external/test-connection', {
                method: 'POST',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify(extPayload)
            });
            const data = await res.json().catch(() => ({}));
            statusEl.innerHTML = '';
            statusEl.style.display = 'block';

            if (res.ok && data.success) {
                const details = [];
                if (data.latency_ms != null) {
                    details.push(window.i18n.t('admin.ai_tagger.external_test_latency', { ms: data.latency_ms }));
                }
                if (data.worker_info?.provider) {
                    details.push(String(data.worker_info.provider));
                }
                if (data.detected_format && data.provider !== 'blombooru_tagger') {
                    details.push(window.i18n.t('admin.ai_tagger.external_test_format', { format: data.detected_format }));
                }
                if (Array.isArray(data.remote_models) && data.provider === 'blombooru_tagger') {
                    details.push(window.i18n.t('admin.ai_tagger.external_test_models', { count: data.remote_models.length }));
                    this.wdExternalModelsMap.clear();
                    data.remote_models.forEach(m => {
                        if (m && m.id) this.wdExternalModelsMap.set(m.id, m);
                    });
                    this.wdExternalOffline = false;
                    await this.updateExternalModeUI();
                }
                const baseMsg = window.i18n.t(data.message_key || 'common.connection_successful');
                const fullMsg = details.length > 0 ? `${baseMsg} (${details.join(', ')})` : baseMsg;
                statusEl.innerHTML = `<div class="bg-success p-3 tag-text"><strong>${escapeHtml(fullMsg)}</strong></div>`;
            } else {
                const errMsg = window.i18n.t(data.message_key || data.detail || 'common.connection_failed');
                statusEl.innerHTML = `<div class="bg-danger p-3 tag-text"><strong>${escapeHtml(window.i18n.t('common.error'))}:</strong> ${escapeHtml(errMsg)}</div>`;
            }
        } catch (e) {
            statusEl.style.display = 'block';
            statusEl.innerHTML = `<div class="bg-danger p-3 tag-text"><strong>${escapeHtml(window.i18n.t('common.error'))}:</strong> ${escapeHtml(window.i18n.t('common.network_error'))}</div>`;
        } finally {
            btn.disabled = false;
            btn.textContent = origText;
        }
    },

    populateMultiFrameSettings(data) {
        const enabledEl = document.getElementById('wd-multi-frame-enabled');
        if (enabledEl && data.multi_frame_enabled != null) enabledEl.checked = Boolean(data.multi_frame_enabled);
        const maxEl = document.getElementById('wd-multi-frame-max-frames');
        if (maxEl && data.multi_frame_max_frames != null) maxEl.value = data.multi_frame_max_frames;
        const consistencyEl = document.getElementById('wd-multi-frame-consistency');
        if (consistencyEl && data.multi_frame_consistency != null) consistencyEl.value = data.multi_frame_consistency;
    },

    async loadAITaggerSettings() {
        try {
            const res = await fetch('/api/ai-tagger/settings');
            if (!res.ok) return;
            const data = await res.json();
            this.initWDExternalControls();
            if (typeof this.initWDAdvancedControls === 'function') this.initWDAdvancedControls();
            this.wdLocalModelsMap.clear();
            const localModels = Array.isArray(data.models) && data.models.length
                ? data.models
                : [{ id: 'pixai-tagger-v1.0', display_name: 'pixai-tagger-v1.0' }];
            localModels.forEach(m => { if (m && m.id) this.wdLocalModelsMap.set(m.id, m); });
            this.wdLocalModelName = data.model_name || localModels[0].id;

            if (data.available === false) {
                const notice = document.getElementById('ai-tagger-unavailable');
                if (notice) {
                    notice.style.display = 'block';
                    if (data.error) {
                        notice.textContent = `${window.i18n.t('admin.ai_tagger.unavailable_local')} Details: ${data.error}`;
                    }
                }
                const modelValue = document.querySelector('#wd-model-select .custom-select-value');
                if (modelValue) modelValue.textContent = window.i18n.t('admin.ai_tagger.unavailable_local');
                return;
            }

            const generalEl = document.getElementById('wd-general-threshold');
            if (generalEl && data.general_threshold != null) generalEl.value = data.general_threshold;

            const charEl = document.getElementById('wd-character-threshold');
            if (charEl && data.character_threshold != null) charEl.value = data.character_threshold;

            this.populateMultiFrameSettings(data);

            const blacklistEl = document.getElementById('wd-blacklisted-tags');
            if (blacklistEl && data.blacklisted_tags) {
                blacklistEl.textContent = data.blacklisted_tags.join(' ');
                setTimeout(() => this.app.tagInputHelper.validateAndStyleTags(blacklistEl), 100);
            }

            // Init blacklisted category buttons
            const blacklistedCategories = new Set(data.blacklisted_categories || []);
            document.querySelectorAll('.wd-category-btn').forEach(btn => {
                const cat = btn.dataset.category;
                this.setCategoryButtonState(btn, blacklistedCategories.has(cat));
                if (!btn.dataset.bound) {
                    btn.dataset.bound = 'true';
                    btn.addEventListener('click', () => {
                        this.setCategoryButtonState(btn, !btn.classList.contains('bg-danger'));
                    });
                }
            });

            const actionBtn = document.getElementById('wd-model-action-btn');
            if (actionBtn && !this.wdModelActionBtnBound) {
                this.wdModelActionBtnBound = true;
                actionBtn.addEventListener('click', () => this.handleWDModelAction());
            }

            this.populateExternalSettings(data);
            await this.updateExternalModeUI();
            window.unsavedChanges?.markFormClean('admin-ai-tagger');
        } catch (e) {
            console.error('Error loading AI Tagger settings:', e);
        }
    },

    setCategoryButtonState(btn, isBlacklisted) {
        if (isBlacklisted) {
            btn.classList.remove('bg', 'hover:border-primary');
            btn.classList.add('bg-danger', 'border-danger', 'tag-text', 'hover:bg-danger');
        } else {
            btn.classList.remove('bg-danger', 'border-danger', 'tag-text', 'hover:bg-danger');
            btn.classList.add('bg', 'hover:border-primary');
        }
    },

    async updateWDModelActionBtn(modelName) {
        const btn = document.getElementById('wd-model-action-btn');
        if (!btn) return;

        if (!modelName || this._isExternalEnabled()) {
            btn.style.display = 'none';
            this.wdModelActionState = null;
            return;
        }

        try {
            const res = await fetch(`/api/ai-tagger/model-status/${encodeURIComponent(modelName)}`);
            if (!res.ok) {
                btn.style.display = 'none';
                this.wdModelActionState = null;
                return;
            }
            const status = await res.json();
            const isDownloaded = Boolean(status.is_downloaded);
            this.wdModelActionState = { modelName, isDownloaded };

            btn.style.display = 'flex';
            if (isDownloaded) {
                btn.className = 'btn-danger p-2 flex items-center justify-center flex-shrink-0 text-xs';
                btn.title = window.i18n.t('common.delete');
                btn.innerHTML = window.Icons.trash({ size: 14 });
            } else {
                btn.className = 'btn-primary p-2 flex items-center justify-center flex-shrink-0 text-xs';
                btn.title = window.i18n.t('common.download');
                btn.innerHTML = window.Icons.download({ size: 14 });
            }
        } catch (e) {
            console.error('Error checking model status:', e);
            btn.style.display = 'none';
            this.wdModelActionState = null;
        }
    },

    async handleWDModelAction() {
        if (!this.wdModelActionState || !this.wdModelActionState.modelName) return;
        const { modelName, isDownloaded } = this.wdModelActionState;

        if (isDownloaded) {
            const modal = new ModalHelper({
                id: 'delete-model-modal',
                type: 'danger',
                title: window.i18n.t('modal.delete_model.title'),
                message: window.i18n.t('modal.delete_model.message', { modelName }),
                confirmText: window.i18n.t('common.delete'),
                cancelText: window.i18n.t('common.cancel'),
                confirmId: 'delete-model-confirm-yes',
                cancelId: 'delete-model-confirm-no',
                onConfirm: async () => {
                    const btn = document.getElementById('wd-model-action-btn');
                    if (btn) btn.disabled = true;
                    try {
                        const res = await fetch(`/api/ai-tagger/model/${encodeURIComponent(modelName)}`, {
                            method: 'DELETE'
                        });
                        if (!res.ok) {
                            const err = await res.json();
                            throw new Error(err.detail || 'Failed to delete model');
                        }
                        app.showNotification(window.i18n.t('notifications.admin.model_deleted'), 'success');
                        await this.updateWDModelActionBtn(modelName);
                    } catch (e) {
                        app.showNotification(e.message, 'error');
                    } finally {
                        if (btn) btn.disabled = false;
                    }
                }
            });
            modal.show();
        } else {
            const downloadModal = new ModelDownloadModal();
            const isReady = await downloadModal.ensureModelReady(modelName);
            if (isReady) {
                await this.updateWDModelActionBtn(modelName);
            }
        }
    },

    async saveAITaggerSettings() {
        const btn = document.getElementById('save-ai-tagger-btn');
        const originalText = btn.textContent;
        btn.disabled = true;
        btn.textContent = window.i18n.t('modal.buttons.saving');

        const generalEl = document.getElementById('wd-general-threshold');
        const charEl = document.getElementById('wd-character-threshold');

        let blacklistedTags = [];
        const blacklistEl = document.getElementById('wd-blacklisted-tags');
        if (blacklistEl) {
            const text = this.app.tagInputHelper.getPlainTextFromDiv(blacklistEl);
            blacklistedTags = text.split(/\s+/).filter(t => t.length > 0);
        }

        const blacklistedCategories = [];
        document.querySelectorAll('.wd-category-btn').forEach(btn => {
            if (btn.classList.contains('bg-danger') && btn.dataset.category) {
                blacklistedCategories.push(btn.dataset.category);
            }
        });

        const multiEnabled = document.getElementById('wd-multi-frame-enabled');
        const multiMax = document.getElementById('wd-multi-frame-max-frames');
        const multiConsistency = document.getElementById('wd-multi-frame-consistency');

        const body = {
            blacklisted_tags: blacklistedTags,
            blacklisted_categories: blacklistedCategories,
            multi_frame_enabled: Boolean(multiEnabled && multiEnabled.checked),
            multi_frame_max_frames: Math.max(1, Math.min(32, parseInt(multiMax?.value || '12', 10) || 12)),
            multi_frame_consistency: Math.max(1, Math.min(100, parseInt(multiConsistency?.value || '30', 10) || 30)),
            external: this.collectExternalFormValues()
        };
        if (generalEl && generalEl.value) body.general_threshold = parseFloat(generalEl.value);
        if (charEl && charEl.value) body.character_threshold = parseFloat(charEl.value);
        if (!body.external.enabled && this.wdLocalModelName) body.model_name = this.wdLocalModelName;
        if (typeof this.collectClampedWDFormValues === 'function') {
            body.inference_config = this.collectClampedWDFormValues();
        }

        try {
            const res = await fetch('/api/ai-tagger/settings', {
                method: 'PUT',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify(body)
            });

            if (!res.ok) {
                const err = await res.json().catch(() => ({}));
                const detail = typeof err.detail === 'string' ? window.i18n.t(err.detail) : null;
                throw new Error(detail || window.i18n.t('notifications.admin.error_saving_settings'));
            }

            const savedData = await res.json();
            if (Array.isArray(savedData.models)) {
                this.wdLocalModelsMap.clear();
                savedData.models.forEach(m => { if (m && m.id) this.wdLocalModelsMap.set(m.id, m); });
            }
            if (savedData.model_name) this.wdLocalModelName = savedData.model_name;
            if (generalEl && savedData.general_threshold != null) generalEl.value = savedData.general_threshold;
            if (charEl && savedData.character_threshold != null) charEl.value = savedData.character_threshold;
            this.populateMultiFrameSettings(savedData);
            this.populateExternalSettings(savedData);
            await this.updateExternalModeUI();
            window.unsavedChanges?.markFormClean('admin-ai-tagger');
            app.showNotification(window.i18n.t('admin.ai_tagger.settings_saved'), 'success');
        } catch (e) {
            app.showNotification(e.message, 'error');
        } finally {
            btn.disabled = false;
            btn.textContent = originalText;
        }
    },

    async loadNearDuplicateSettings() {
        if (!document.getElementById('near-duplicates-settings-form')) return;
        try {
            const res = await fetch('/api/admin/near-duplicates');
            if (!res.ok) return;
            const data = await res.json();

            const enabledEl = document.getElementById('near-duplicates-enabled');
            if (enabledEl) enabledEl.checked = !!data.enabled;
            const distanceEl = document.getElementById('near-duplicates-max-distance');
            if (distanceEl && data.max_distance != null) distanceEl.value = data.max_distance;
        } catch (e) {
            console.error('Failed to load near-duplicate settings:', e);
        }
    },

    async saveNearDuplicateSettings() {
        const btn = document.getElementById('save-near-duplicates-btn');
        const originalText = btn.textContent;
        btn.disabled = true;

        const enabledEl = document.getElementById('near-duplicates-enabled');
        const distanceEl = document.getElementById('near-duplicates-max-distance');
        const body = { enabled: !!(enabledEl && enabledEl.checked) };
        if (distanceEl && distanceEl.value !== '') {
            body.max_distance = Math.max(0, Math.min(64, parseInt(distanceEl.value, 10) || 0));
        }

        try {
            const res = await fetch('/api/admin/near-duplicates', {
                method: 'PUT',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify(body)
            });
            if (!res.ok) {
                const err = await res.json().catch(() => ({}));
                throw new Error(typeof err.detail === 'string' ? err.detail : 'Failed to save settings');
            }
            const data = await res.json();
            if (distanceEl) distanceEl.value = data.max_distance;
            app.showNotification(window.i18n.t('admin.settings.settings_saved'), 'success');
        } catch (e) {
            app.showNotification(e.message, 'error');
        } finally {
            btn.disabled = false;
            btn.textContent = originalText;
        }
    },

    async checkNearDuplicateBackfillStatus() {
        if (window.maintenanceJobRunner) {
            await window.maintenanceJobRunner.checkJob('near_duplicate_backfill');
        }
    },

    async startNearDuplicateBackfill() {
        if (window.maintenanceJobRunner) {
            await window.maintenanceJobRunner.start('near_duplicate_backfill');
        }
    },

    async pollNearDuplicateBackfill() {
        if (window.maintenanceJobRunner) {
            await window.maintenanceJobRunner.poll('near_duplicate_backfill');
        }
    },
});
