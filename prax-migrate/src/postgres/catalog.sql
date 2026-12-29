WITH ext AS (
    SELECT classid, objid FROM pg_depend WHERE deptype = 'e'
),
ns AS (
    SELECT n.oid, quote_ident(n.nspname) AS name
    FROM pg_namespace n
    WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'
      -- Only the schemas asked for, when any are: others may be changing.
      AND ($1::text IS NULL
           OR quote_ident(n.nspname) IN (SELECT jsonb_array_elements_text($1::text::jsonb)))
      AND NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_namespace'::regclass AND objid = n.oid)
),
rel AS (
    SELECT c.oid, c.relkind::text AS kind, ns.name AS schema,
           ns.name || '.' || quote_ident(c.relname) AS name
    FROM pg_class c JOIN ns ON ns.oid = c.relnamespace
    WHERE NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_class'::regclass AND objid = c.oid)
),
typ AS (
    SELECT t.*, ns.name AS schema, ns.name || '.' || quote_ident(t.typname) AS name
    FROM pg_type t JOIN ns ON ns.oid = t.typnamespace
    WHERE NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_type'::regclass AND objid = t.oid)
),
seq AS (
    SELECT rel.*, (
        SELECT d.refobjid::regclass::text FROM pg_depend d
        WHERE d.classid = 'pg_class'::regclass AND d.objid = rel.oid AND d.objsubid = 0
          AND d.refclassid = 'pg_class'::regclass AND d.refobjsubid > 0 AND d.deptype IN ('a', 'i')
        LIMIT 1
    ) AS owner_table, (
        SELECT quote_ident(a.attname) FROM pg_depend d
        JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
        WHERE d.classid = 'pg_class'::regclass AND d.objid = rel.oid AND d.objsubid = 0
          AND d.refclassid = 'pg_class'::regclass AND d.refobjsubid > 0 AND d.deptype IN ('a', 'i')
        LIMIT 1
    ) AS owner_column
    FROM rel WHERE rel.kind = 'S'
),
fun AS (
    SELECT p.oid, p.prokind, ns.name AS schema, p.oid::regprocedure::text AS name
    FROM pg_proc p JOIN ns ON ns.oid = p.pronamespace
    WHERE NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_proc'::regclass AND objid = p.oid)
),
-- How a trigger fires, when not as it was made. Internal ones enforce a
-- constraint, or are a partition's copy of its parent's.
firing (state, how) AS (
    VALUES ('D', ' disabled'), ('R', ' on replica'), ('A', ' always')
),
objects (kind, schema, name, definition, relation, oid) AS (
    SELECT 'schema', name, name, '', NULL, oid FROM ns WHERE name <> 'public'
    UNION ALL
    SELECT 'extension', NULL, quote_ident(e.extname), 'schema ' || quote_ident(n.nspname), NULL, e.oid
    FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace
    WHERE e.extname <> 'plpgsql'
    UNION ALL
    SELECT 'enum', schema, name,
           (SELECT string_agg(quote_literal(enumlabel), ', ' ORDER BY enumsortorder)
            FROM pg_enum WHERE enumtypid = typ.oid),
           NULL, oid
    FROM typ WHERE typtype = 'e'
    UNION ALL
    SELECT 'domain', schema, name,
           concat_ws(' ', format_type(typbasetype, typtypmod),
                     CASE WHEN typcollation <> 0 THEN 'collate ' || typcollation::regcollation END,
                     CASE WHEN typnotnull THEN 'not null' END, 'default ' || typdefault,
                     (SELECT string_agg(quote_ident(conname) || ' ' || pg_get_constraintdef(c.oid),
                                        ' ' ORDER BY conname)
                      FROM pg_constraint c WHERE c.contypid = typ.oid AND c.contype = 'c')),
           NULL, oid
    FROM typ WHERE typtype = 'd'
    UNION ALL
    SELECT 'type', schema, name,
           (SELECT string_agg(quote_ident(attname) || ' ' || format_type(atttypid, atttypmod), ', '
                              ORDER BY attnum)
            FROM pg_attribute WHERE attrelid = typ.typrelid AND attnum > 0 AND NOT attisdropped),
           NULL, oid
    FROM typ WHERE typtype = 'c'
      AND EXISTS (SELECT 1 FROM pg_class WHERE oid = typ.typrelid AND relkind = 'c')
    UNION ALL
    SELECT 'range', schema, name,
           (SELECT concat_ws(' ', format_type(rngsubtype, NULL), rngsubopc::regclass::text,
                             nullif(rngcanonical::oid, 0)::regproc, nullif(rngsubdiff::oid, 0)::regproc)
            FROM pg_range WHERE rngtypid = typ.oid),
           NULL, oid
    FROM typ WHERE typtype = 'r'
    UNION ALL
    SELECT 'collation', ns.name, ns.name || '.' || quote_ident(collname),
           concat_ws(' ', 'provider', collprovider::text,
                     CASE WHEN NOT collisdeterministic THEN 'nondeterministic' END,
                     collcollate, collctype,
                     coalesce(to_jsonb(c) ->> 'colllocale', to_jsonb(c) ->> 'colliculocale'),
                     'rules ' || (to_jsonb(c) ->> 'collicurules')),
           NULL, c.oid
    FROM pg_collation c JOIN ns ON ns.oid = c.collnamespace
    WHERE NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_collation'::regclass AND objid = c.oid)
    UNION ALL
    SELECT 'text search configuration', ns.name, ns.name || '.' || quote_ident(cfgname),
           concat_ws(' ', 'parser', p.prsname, (
               SELECT string_agg(k.alias || ' ' || m.mapdict::regdictionary, ', '
                                 ORDER BY k.alias, m.mapseqno)
               FROM pg_ts_config_map m JOIN ts_token_type(c.cfgparser) k ON k.tokid = m.maptokentype
               WHERE m.mapcfg = c.oid)),
           NULL, c.oid
    FROM pg_ts_config c JOIN ns ON ns.oid = c.cfgnamespace JOIN pg_ts_parser p ON p.oid = c.cfgparser
    WHERE NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_ts_config'::regclass AND objid = c.oid)
    UNION ALL
    SELECT 'text search dictionary', ns.name, ns.name || '.' || quote_ident(dictname),
           concat_ws(' ', t.tmplname, dictinitoption), NULL, d.oid
    FROM pg_ts_dict d JOIN ns ON ns.oid = d.dictnamespace JOIN pg_ts_template t ON t.oid = d.dicttemplate
    WHERE NOT EXISTS (SELECT 1 FROM ext WHERE classid = 'pg_ts_dict'::regclass AND objid = d.oid)
    UNION ALL
    SELECT CASE rel.kind WHEN 'f' THEN 'foreign table' WHEN 'v' THEN 'view'
                         WHEN 'm' THEN 'materialized view' ELSE 'table' END,
           schema, name,
           concat_ws(' ',
                     CASE relpersistence WHEN 'u' THEN 'unlogged' END,
                     CASE WHEN rel.kind = 'p' THEN 'partition by ' || pg_get_partkeydef(rel.oid) END,
                     (SELECT string_agg('inherits ' || inhparent::regclass::text, ' ' ORDER BY inhseqno)
                      FROM pg_inherits WHERE inhrelid = rel.oid),
                     CASE WHEN relispartition THEN pg_get_expr(relpartbound, rel.oid) END,
                     CASE WHEN relrowsecurity THEN 'row security' END,
                     CASE WHEN relforcerowsecurity THEN 'forced' END,
                     CASE WHEN relreplident <> 'd' AND rel.kind <> 'm'
                          THEN 'replica identity ' || relreplident::text END,
                     'with (' || (SELECT string_agg(o, ', ' ORDER BY o) FROM unnest(reloptions) o) || ')',
                     CASE WHEN rel.kind IN ('v', 'm') THEN pg_get_viewdef(rel.oid) END),
           name, rel.oid
    FROM rel JOIN pg_class c ON c.oid = rel.oid WHERE rel.kind IN ('r', 'p', 'f', 'v', 'm')
    UNION ALL
    SELECT 'column', schema, name || '.' || quote_ident(attname),
           concat_ws(' ', format_type(atttypid, atttypmod),
                     CASE WHEN attcollation <> 0 AND attcollation <> t.typcollation
                          THEN 'collate ' || attcollation::regcollation END,
                     CASE WHEN attnotnull THEN 'not null' END,
                     CASE attidentity WHEN 'a' THEN 'identity always' WHEN 'd' THEN 'identity' END,
                     CASE attgenerated WHEN 's' THEN 'stored' WHEN 'v' THEN 'virtual' END,
                     CASE WHEN attgenerated <> '' THEN 'generated ' ELSE 'default ' END
                         || regexp_replace(pg_get_expr(adbin, adrelid), '^CURRENT_TIMESTAMP$', 'now()'),
                     CASE WHEN attstorage <> t.typstorage THEN 'storage ' || attstorage::text END,
                     'compression ' || nullif(to_jsonb(a) ->> 'attcompression', ''),
                     'statistics ' || nullif(attstattarget, -1),
                     'with (' || (SELECT string_agg(o, ', ' ORDER BY o) FROM unnest(attoptions) o
                                -- Newer servers keep a version of their own there.
                                WHERE o LIKE 'n\_distinct%') || ')'),
           name, rel.oid
    FROM rel
    JOIN pg_attribute a ON a.attrelid = rel.oid AND a.attnum > 0 AND NOT a.attisdropped
    JOIN pg_type t ON t.oid = a.atttypid
    LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
    WHERE rel.kind IN ('r', 'p', 'f')
    UNION ALL
    SELECT 'constraint', schema, name || '.' || quote_ident(conname),
           pg_get_constraintdef(c.oid) || coalesce(
               (SELECT string_agg(DISTINCT how, '' ORDER BY how) FROM pg_trigger t
                JOIN firing ON state = tgenabled WHERE t.tgconstraint = c.oid AND tgisinternal), ''),
           name, c.oid
    FROM pg_constraint c JOIN rel ON rel.oid = c.conrelid
    -- A valid `NOT NULL` is the column's.
    WHERE c.contype <> 'n' OR NOT c.convalidated
    UNION ALL
    SELECT 'index', rel.schema, rel.name,
           pg_get_indexdef(i.indexrelid) || CASE WHEN i.indisvalid AND i.indisready THEN ''
                                                      ELSE ' invalid' END,
           t.name, rel.oid
    FROM pg_index i JOIN rel ON rel.oid = i.indexrelid JOIN rel t ON t.oid = i.indrelid
    UNION ALL
    SELECT 'sequence', schema, name,
           concat_ws(' ', format_type(seqtypid, NULL), 'start', seqstart, 'increment', seqincrement,
                     'min', seqmin, 'max', seqmax, 'cache', seqcache,
                     CASE WHEN seqcycle THEN 'cycle' END,
                     'owned by ' || owner_table || '.' || owner_column),
           coalesce(owner_table, name), oid
    FROM seq JOIN pg_sequence s ON s.seqrelid = seq.oid
    UNION ALL
    SELECT CASE prokind WHEN 'a' THEN 'aggregate' ELSE 'function' END, schema, name,
           CASE WHEN prokind = 'a'
                THEN (SELECT concat_ws(' ', aggkind::text, aggnumdirectargs, aggtransfn::text,
                                       format_type(aggtranstype, NULL), 'initial ' || agginitval,
                                       'final ' || nullif(aggfinalfn::oid, 0)::regproc,
                                       aggfinalextra, aggfinalmodify::text,
                                       'combine ' || nullif(aggcombinefn::oid, 0)::regproc,
                                       'serial ' || nullif(aggserialfn::oid, 0)::regproc,
                                       'deserial ' || nullif(aggdeserialfn::oid, 0)::regproc,
                                       'moving ' || nullif(aggmtransfn::oid, 0)::regproc,
                                       nullif(aggminvtransfn::oid, 0)::regproc,
                                       format_type(nullif(aggmtranstype, 0), NULL),
                                       'initial ' || aggminitval,
                                       'final ' || nullif(aggmfinalfn::oid, 0)::regproc,
                                       aggmfinalextra, aggmfinalmodify::text,
                                       'sort ' || nullif(aggsortop, 0)::regoperator,
                                       'parallel ' || (SELECT proparallel::text FROM pg_proc
                                                       WHERE pg_proc.oid = fun.oid))
                      FROM pg_aggregate WHERE aggfnoid = fun.oid)
                ELSE pg_get_functiondef(CASE WHEN prokind <> 'a' THEN oid END) END,
           NULL, oid
    FROM fun
    UNION ALL
    SELECT 'trigger', schema, name || '.' || quote_ident(tgname),
           pg_get_triggerdef(t.oid) || coalesce(how, ''), name, t.oid
    FROM pg_trigger t JOIN rel ON rel.oid = t.tgrelid LEFT JOIN firing ON state = tgenabled
    -- Before PostgreSQL 15 a partition's copy is internal.
    WHERE NOT tgisinternal OR (tgconstraint = 0 AND how IS NOT NULL)
    UNION ALL
    SELECT 'rule', schema, name || '.' || quote_ident(rulename),
           pg_get_ruledef(r.oid) || CASE ev_enabled WHEN 'O' THEN '' ELSE ' ' || ev_enabled::text END,
           name, r.oid
    FROM pg_rewrite r JOIN rel ON rel.oid = r.ev_class WHERE rulename <> '_RETURN'
    UNION ALL
    SELECT 'policy', schema, name || '.' || quote_ident(polname),
           concat_ws(' ', CASE WHEN polpermissive THEN 'permissive' ELSE 'restrictive' END, polcmd::text,
                     'to ' || (SELECT string_agg(CASE WHEN r = 0 THEN 'public'
                                                      ELSE quote_ident(pg_get_userbyid(r)) END, ', '
                                                 ORDER BY pg_get_userbyid(r))
                               FROM unnest(polroles) r),
                     'using (' || pg_get_expr(polqual, polrelid) || ')',
                     'with check (' || pg_get_expr(polwithcheck, polrelid) || ')'),
           name, p.oid
    FROM pg_policy p JOIN rel ON rel.oid = p.polrelid
    UNION ALL
    SELECT 'statistics', ns.name, ns.name || '.' || quote_ident(stxname), pg_get_statisticsobjdef(s.oid),
           rel.name, s.oid
    FROM pg_statistic_ext s JOIN ns ON ns.oid = s.stxnamespace JOIN rel ON rel.oid = s.stxrelid
    UNION ALL
    SELECT 'comment', schema, name || coalesce('.' || quote_ident(a.attname), ''), d.description,
           coalesce((SELECT i.indrelid::regclass::text FROM pg_index i WHERE i.indexrelid = rel.oid),
                    (SELECT owner_table FROM seq WHERE seq.oid = rel.oid), name),
           rel.oid
    FROM pg_description d JOIN rel ON rel.oid = d.objoid
    LEFT JOIN pg_attribute a ON a.attrelid = d.objoid AND a.attnum = d.objsubid AND d.objsubid > 0
    WHERE d.classoid = 'pg_class'::regclass
      AND NOT (rel.kind IN ('v', 'm') AND d.description ~ '(^|\n)prax:view:v')
    UNION ALL
    SELECT 'type comment', schema, name, d.description, NULL, typ.oid
    FROM pg_description d JOIN typ ON typ.oid = d.objoid WHERE d.classoid = 'pg_type'::regclass
    UNION ALL
    SELECT 'function comment', schema, name, d.description, NULL, fun.oid
    FROM pg_description d JOIN fun ON fun.oid = d.objoid WHERE d.classoid = 'pg_proc'::regclass
    UNION ALL
    SELECT 'constraint comment', schema, name || '.' || quote_ident(conname), d.description, name, c.oid
    FROM pg_description d JOIN pg_constraint c ON c.oid = d.objoid JOIN rel ON rel.oid = c.conrelid
    WHERE d.classoid = 'pg_constraint'::regclass
    UNION ALL
    SELECT 'trigger comment', schema, name || '.' || quote_ident(tgname), d.description, name, t.oid
    FROM pg_description d JOIN pg_trigger t ON t.oid = d.objoid JOIN rel ON rel.oid = t.tgrelid
    WHERE d.classoid = 'pg_trigger'::regclass
    UNION ALL
    SELECT 'policy comment', schema, name || '.' || quote_ident(polname), d.description, name, p.oid
    FROM pg_description d JOIN pg_policy p ON p.oid = d.objoid JOIN rel ON rel.oid = p.polrelid
    WHERE d.classoid = 'pg_policy'::regclass
    UNION ALL
    SELECT 'rule comment', schema, name || '.' || quote_ident(rulename), d.description, name, r.oid
    FROM pg_description d JOIN pg_rewrite r ON r.oid = d.objoid JOIN rel ON rel.oid = r.ev_class
    WHERE d.classoid = 'pg_rewrite'::regclass
    UNION ALL
    SELECT 'statistics comment', ns.name, ns.name || '.' || quote_ident(stxname), d.description,
           rel.name, s.oid
    FROM pg_description d JOIN pg_statistic_ext s ON s.oid = d.objoid
    JOIN ns ON ns.oid = s.stxnamespace JOIN rel ON rel.oid = s.stxrelid
    WHERE d.classoid = 'pg_statistic_ext'::regclass
    UNION ALL
    SELECT 'schema comment', name, name, d.description, NULL, ns.oid
    FROM pg_description d JOIN ns ON ns.oid = d.objoid
    WHERE d.classoid = 'pg_namespace'::regclass AND name <> 'public'
)
SELECT kind::text, schema::text, name::text, coalesce(definition, '')::text AS definition,
       relation::text, oid::bigint
FROM objects ORDER BY kind, name
