import fs from 'node:fs';
import {
  aiCorrectionRange,
  aiRequest,
  aiSentenceAt,
  aiSentencesInRange,
  aiSuggestions,
} from '../../../../packages/shared/src/ai-localisation.mts';
import {
  canDecideSuggestions,
  canEditDocument,
  documentControlAllowed,
  isEnglishDocument,
  isModContributorOnly,
} from '../../../../packages/shared/src/document-permissions.mts';
import { replacementLanguageProfile } from '../../../../packages/shared/src/key-replacement-language.mts';
import { parseLocalisationKeys } from '../../../../packages/shared/src/localisation-keys.mts';
import {
  compareTechnicalInsertions,
  technicalInsertions,
} from '../../../../packages/shared/src/localisation-markup.mts';
import {
  localisationLanguage,
  parseLocalisationRecords,
} from '../../../../packages/shared/src/localisation-records.mts';
import {
  parseKeyReplacementBatch,
  replaceLocalisationValues,
  scanLocalisationEntries,
} from '../../../../packages/shared/src/localisation-replace.mts';
import { mergeConflictId, mergeStateRevision } from '../../../../packages/shared/src/merge-state.mts';
import { decodeMergeText, encodeMergeText } from '../../../../packages/shared/src/merge-wire.mts';
import {
  accumulateLocalisationVariant,
  captureLocalisationVariant,
  localisationChangedKeys,
  localisationSelectionChanges,
  localisationVariantConflicts,
  mergeLocalisationThreeWay,
  projectLocalisationOwnership,
  projectLocalisationVariant,
  setLocalisationSelection,
} from '../../../../packages/shared/src/merge.mts';
import { validateClientMessage, validateServerMessage } from '../../../../packages/shared/src/protocol-schema.mts';
import {
  computeSingleReplace,
  normaliseLineEndings,
  preserveLineEndings,
  utf16IndexToUtf8ByteOffset,
  utf8ByteOffsetToUtf16Index,
} from '../../../../packages/shared/src/text.mts';
import { resolveUiLanguage, setUiLanguage, uiMessage, uiText } from '../../../../packages/shared/src/ui-language.mts';

const input = JSON.parse(fs.readFileSync(0, 'utf8'));
const operation = process.argv[2];

function mapFromEntries(entries) {
  return new Map(entries);
}

let output;
switch (operation) {
  case 'merge_three_way':
    output = mergeLocalisationThreeWay(
      input.base,
      input.collaborative,
      input.external,
      input.resolutions ?? {},
    );
    break;
  case 'changed_keys':
    output = [...localisationChangedKeys(input.previous, input.current)];
    break;
  case 'capture_variant':
    output = [...captureLocalisationVariant(input.previous, input.current)];
    break;
  case 'accumulate_variant':
    output = [
      ...accumulateLocalisationVariant(
        input.git,
        mapFromEntries(input.variant),
        input.previous,
        input.current,
      ),
    ];
    break;
  case 'project_variant':
    output = projectLocalisationVariant(input.git, mapFromEntries(input.variant));
    break;
  case 'variant_conflicts':
    output = localisationVariantConflicts(
      input.git,
      input.variants.map(([id, entries]) => [id, mapFromEntries(entries)]),
      mapFromEntries(input.ownerNames),
    );
    break;
  case 'project_ownership':
    output = projectLocalisationOwnership(
      input.git,
      input.current,
      mapFromEntries(input.ownership),
      input.userId,
    );
    break;
  case 'selection_changes':
    output = localisationSelectionChanges(input.git, input.shared, input.local);
    break;
  case 'set_selection':
    output = setLocalisationSelection(
      input.git,
      input.shared,
      input.local,
      input.changeId,
      input.include,
    );
    break;
  case 'merge_state':
    output = {
      revision: mergeStateRevision(...input.texts),
      conflictId: mergeConflictId(input.revision, input.key),
    };
    break;
  case 'encode_merge_text':
    output = encodeMergeText(input.reference, input.text);
    break;
  case 'decode_merge_text':
    output = decodeMergeText(input.reference, input.patch);
    break;
  case 'parse_batch':
    output = parseKeyReplacementBatch(input.source, { mode: input.mode, language: input.language });
    break;
  case 'scan_and_replace':
    output = {
      scanned: scanLocalisationEntries(input.text),
      replaced: replaceLocalisationValues(input.text, input.replacements),
    };
    break;
  case 'records_and_lang':
    output = {
      records: parseLocalisationRecords(input.text).map((r) => ({
        key: r.key,
        lineNumber: r.lineNumber,
        value: r.value,
        fault: r.fault,
      })),
      language: localisationLanguage(input.filePath, input.text),
      keys: parseLocalisationKeys(input.text).map((k) => ({
        key: k.key,
        byteIndex: utf16IndexToUtf8ByteOffset(input.text, k.index),
      })),
    };
    break;
  case 'markup_and_profile':
    output = {
      insertions: technicalInsertions(input.russian).map((t) => ({
        kind: t.kind,
        name: t.name,
        formatter: t.formatter,
        startByte: utf16IndexToUtf8ByteOffset(input.russian, t.start),
        endByte: utf16IndexToUtf8ByteOffset(input.russian, t.end),
      })),
      diff: compareTechnicalInsertions(input.russian, input.english, input.equivalences ?? {}),
      profile: replacementLanguageProfile(input.russian),
    };
    break;
  case 'ai_helpers':
    output = {
      sentences: aiSentencesInRange(input.text, input.start, input.end, input.language),
      sentenceAt: aiSentenceAt(input.text, input.start, input.end, input.language),
      correction: aiCorrectionRange(input.original, input.corrected),
      request: aiRequest(input.request),
      suggestions: aiSuggestions(input.suggestionsPayload, aiRequest(input.request)),
    };
    break;
  case 'permissions':
    output = input.cases.map((c) => ({
      modOnly: isModContributorOnly(c.actor),
      english: isEnglishDocument(c.doc),
      canEdit: canEditDocument(c.actor, c.doc),
      canDecide: canDecideSuggestions(c.actor),
      control: documentControlAllowed(c.actor, c.doc, c.control),
    }));
    break;
  case 'text_helpers':
    output = {
      normalised: normaliseLineEndings(input.text),
      preserved: preserveLineEndings(input.text, input.reference, input.preferred ?? ''),
      singleReplace: computeSingleReplace(input.previous, input.next),
      utf16: utf8ByteOffsetToUtf16Index(input.unicode, input.byteOffset),
      utf8: utf16IndexToUtf8ByteOffset(input.unicode, input.utf16Index),
    };
    break;
  case 'protocol':
    output = {
      clientOk: input.client.map((m) => {
        try {
          validateClientMessage(m);
          return true;
        } catch {
          return false;
        }
      }),
      serverOk: input.server.map((m) => {
        try {
          validateServerMessage(m);
          return true;
        } catch {
          return false;
        }
      }),
    };
    break;
  case 'ui_language':
    setUiLanguage(input.language);
    output = {
      resolved: resolveUiLanguage(input.preference, input.culture),
      text: uiText(input.source, ...(input.values ?? [])),
      message: uiMessage(input.diagnostic),
    };
    break;
  default:
    throw new Error(`Unknown operation: ${operation}`);
}

process.stdout.write(JSON.stringify(output));
