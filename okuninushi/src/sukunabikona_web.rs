//! Knowledge base pages: a per-project
//! knowledge base separate from the Wiki, modeled on the Redmine
//! knowledgebase plugin — hierarchical categories holding versioned
//! articles. Permissions mirror the Wiki exactly (any member reads,
//! admin/developer write); bodies render through the same Markdown
//! pipeline as Wiki pages, so `[[Wiki page]]` and `#n` references
//! work in articles too.

use std::collections::HashMap;

use kunitokotachi::{Request, Response};

use crate::db::{self, KbArticle, KbCategory, Project, User};
use crate::markdown;
use crate::web::{
    self, csrf_field, error_summary, esc, field, field_error, fmt_ts, FormError,
};
use crate::{futsunushi, i18n};
use crate::AppState;

struct Ctx {
    user: User,
    project: Project,
    role: String,
    csrf: String,
}

fn load(state: &AppState, req: &Request) -> Result<Ctx, Response> {
    let user = web::require_user(state, &req.headers)?;
    let key = req.param("key").unwrap_or("").to_string();
    let (project, role) = web::load_project_for(state, &user, &key).ok_or_else(web::not_found)?;
    Ok(Ctx {
        user,
        project,
        role,
        csrf: futsunushi::csrf_token(&req.headers),
    })
}

/// Same write roles as the Wiki: admin and developer.
fn can_write(role: &str) -> bool {
    role == "admin" || role == "developer"
}

fn kb_page(ctx: &Ctx, title: &str, body: &str) -> Response {
    web::page(title, Some(&ctx.user), &ctx.csrf, body)
}

/// A form re-render after a validation failure.
fn kb_page_400(ctx: &Ctx, title: &str, body: &str) -> Response {
    let mut resp = kb_page(ctx, title, body);
    resp.status = 400;
    resp
}

fn load_category(state: &AppState, ctx: &Ctx, req: &Request) -> Result<KbCategory, Response> {
    let id: i64 = req
        .param("id")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::kb_category_by_id(&conn, id)
        .ok()
        .flatten()
        .filter(|c| c.project_id == ctx.project.id)
        .ok_or_else(web::not_found)
}

fn load_article(state: &AppState, ctx: &Ctx, req: &Request) -> Result<KbArticle, Response> {
    let id: i64 = req
        .param("id")
        .unwrap_or("")
        .parse()
        .map_err(|_| web::not_found())?;
    let conn = state.db.lock().unwrap();
    db::kb_article_by_id(&conn, id)
        .ok()
        .flatten()
        .filter(|a| a.project_id == ctx.project.id)
        .ok_or_else(web::not_found)
}

fn user_name(state: &AppState, user_id: i64) -> String {
    let conn = state.db.lock().unwrap();
    db::user_by_id(&conn, user_id)
        .ok()
        .flatten()
        .map(|u| if u.display_name.is_empty() { u.login } else { u.display_name })
        .unwrap_or_else(|| "?".to_string())
}

/// Breadcrumbs: project / KB [/ category] [/ article].
fn kb_crumbs(ctx: &Ctx, tail: Vec<(String, String)>) -> String {
    let lang = &ctx.user.locale;
    let mut items = vec![(
        i18n::t(lang, "nav.kb").to_string(),
        format!("/{}/kb", ctx.project.key),
    )];
    items.extend(tail);
    web::project_crumbs(lang, &ctx.project, items)
}

/// Link context for rendering article bodies: the same
/// cross-references the Wiki offers.
fn build_link_ctx(state: &AppState, project: &Project) -> markdown::LinkCtx {
    let conn = state.db.lock().unwrap();
    let wiki_titles = db::list_wiki_pages(&conn, project.id)
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.title)
        .collect();
    let issue_numbers = db::all_issues(&conn, project.id)
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.number)
        .collect();
    markdown::LinkCtx {
        project_key: project.key.clone(),
        wiki_titles,
        issue_numbers,
        page_title: None,
        attachments: HashMap::new(),
    }
}

/// Children of `parent` in display order (the list is pre-sorted).
fn children_of<'a>(cats: &'a [KbCategory], parent: Option<i64>) -> Vec<&'a KbCategory> {
    cats.iter().filter(|c| c.parent_id == parent).collect()
}

/// Hierarchical <option> list of categories (depth shown by
/// indentation), for the article/category forms.
fn category_options(
    cats: &[KbCategory],
    selected: Option<i64>,
    exclude: Option<i64>,
) -> String {
    fn walk(
        out: &mut String,
        cats: &[KbCategory],
        parent: Option<i64>,
        depth: usize,
        selected: Option<i64>,
        exclude: Option<i64>,
    ) {
        for c in children_of(cats, parent) {
            if Some(c.id) == exclude {
                continue; // a category cannot be its own parent
            }
            let sel = if selected == Some(c.id) { " selected" } else { "" };
            out.push_str(&format!(
                "<option value=\"{}\"{}>{}{}</option>",
                c.id,
                sel,
                "&nbsp;&nbsp;".repeat(depth),
                esc(&c.name)
            ));
            walk(out, cats, Some(c.id), depth + 1, selected, exclude);
        }
    }
    let mut out = String::new();
    walk(&mut out, cats, None, 0, selected, exclude);
    out
}

/// True when making `new_parent` the parent of `category_id` would
/// create a cycle (the new parent is the category itself or one of
/// its descendants).
fn would_cycle(cats: &[KbCategory], category_id: i64, new_parent: Option<i64>) -> bool {
    let mut cur = new_parent;
    while let Some(id) = cur {
        if id == category_id {
            return true;
        }
        cur = cats.iter().find(|c| c.id == id).and_then(|c| c.parent_id);
    }
    false
}

/// One article row (title link + meta) used by every list.
fn article_row(state: &AppState, ctx: &Ctx, article: &KbArticle) -> String {
    let lang = &ctx.user.locale;
    format!(
        "<li><a href=\"/{key}/kb/articles/{id}\">{title}</a> \
         <span class=\"tree-meta\">{meta}</span></li>",
        key = ctx.project.key,
        id = article.id,
        title = esc(&article.title),
        meta = esc(&i18n::tf(
            lang,
            "kb.article_meta",
            &[
                ("author", &user_name(state, article.author_id)),
                ("date", &fmt_ts(article.updated_at)),
            ],
        )),
    )
}

/// Recursive category tree for the KB top page: name link, article
/// count, description, then child categories nested below.
fn category_tree(
    state: &AppState,
    ctx: &Ctx,
    cats: &[KbCategory],
    counts: &HashMap<i64, usize>,
    parent: Option<i64>,
) -> String {
    let kids = children_of(cats, parent);
    if kids.is_empty() {
        return String::new();
    }
    let lang = &ctx.user.locale;
    let mut out = String::from("<ul class=\"wiki-tree\">");
    for c in kids {
        let count = counts.get(&c.id).copied().unwrap_or(0);
        let desc = if c.description.trim().is_empty() {
            String::new()
        } else {
            format!(
                "<div class=\"tree-meta\">{}</div>",
                markdown::render_markdown(&c.description)
            )
        };
        out.push_str(&format!(
            "<li><a href=\"/{key}/kb/categories/{id}\">{name}</a> \
             <span class=\"tree-meta\">({count})</span>{desc}{children}</li>",
            key = ctx.project.key,
            id = c.id,
            name = esc(&c.name),
            count = i18n::tf(lang, "kb.article_count", &[("count", &count.to_string())]),
            desc = desc,
            children = category_tree(state, ctx, cats, counts, Some(c.id)),
        ));
    }
    out.push_str("</ul>");
    out
}

// ---------- KB top ----------

pub async fn kb_index(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let (cats, articles, recent) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default(),
            db::list_kb_articles(&conn, ctx.project.id).unwrap_or_default(),
            db::list_kb_articles_recent(&conn, ctx.project.id, 10).unwrap_or_default(),
        )
    };
    let mut counts: HashMap<i64, usize> = HashMap::new();
    for a in &articles {
        if let Some(cid) = a.category_id {
            *counts.entry(cid).or_insert(0) += 1;
        }
    }
    let uncategorized: Vec<&KbArticle> =
        articles.iter().filter(|a| a.category_id.is_none()).collect();

    let write = can_write(&ctx.role);
    let actions = if write {
        format!(
            "<p><a class=\"btn\" href=\"/{key}/kb/articles/new\">{new_article}</a> \
             <a class=\"btn\" href=\"/{key}/kb/categories/new\">{new_category}</a></p>",
            key = ctx.project.key,
            new_article = i18n::t(&lang, "kb.new_article"),
            new_category = i18n::t(&lang, "kb.new_category"),
        )
    } else {
        String::new()
    };

    let tree = category_tree(&state, &ctx, &cats, &counts, None);
    let categories_html = if cats.is_empty() {
        format!(
            "<div class=\"blankslate\"><p>{}</p></div>",
            i18n::t(&lang, "kb.categories_empty")
        )
    } else {
        tree
    };
    let uncategorized_html = if uncategorized.is_empty() {
        String::new()
    } else {
        let rows: String = uncategorized
            .iter()
            .map(|a| article_row(&state, &ctx, a))
            .collect();
        format!(
            "<h3>{}</h3><ul class=\"list\">{}</ul>",
            i18n::t(&lang, "kb.uncategorized"),
            rows
        )
    };
    let recent_html = if recent.is_empty() {
        format!(
            "<div class=\"blankslate\"><p>{}</p></div>",
            i18n::t(&lang, "kb.articles_empty")
        )
    } else {
        let rows: String = recent
            .iter()
            .map(|a| article_row(&state, &ctx, a))
            .collect();
        format!("<ul class=\"list\">{}</ul>", rows)
    };

    let tabs = crate::web::project_tabs(&state, &lang, &ctx.project, &ctx.role, "kb");
    let body = format!(
        "{crumbs}{tabs}<h1>{heading}</h1>{actions}\
         <h2>{categories}</h2>{categories_html}{uncategorized_html}\
         <h2>{recent_heading}</h2>{recent_html}",
        crumbs = kb_crumbs(&ctx, vec![]),
        tabs = tabs,
        heading = i18n::t(&lang, "kb.index_heading"),
        actions = actions,
        categories = i18n::t(&lang, "kb.categories"),
        categories_html = categories_html,
        uncategorized_html = uncategorized_html,
        recent_heading = i18n::t(&lang, "kb.recent_articles"),
        recent_html = recent_html,
    );
    let title = i18n::t(&lang, "kb.index_heading").to_string();
    kb_page(&ctx, &title, &body)
}

// ---------- categories ----------

pub async fn kb_category_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let category = match load_category(&state, &ctx, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let (cats, articles) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default(),
            db::list_kb_articles_in_category(&conn, ctx.project.id, Some(category.id))
                .unwrap_or_default(),
        )
    };
    let mut counts: HashMap<i64, usize> = HashMap::new();
    {
        let conn = state.db.lock().unwrap();
        for a in db::list_kb_articles(&conn, ctx.project.id).unwrap_or_default() {
            if let Some(cid) = a.category_id {
                *counts.entry(cid).or_insert(0) += 1;
            }
        }
    }

    let write = can_write(&ctx.role);
    let actions = if write {
        format!(
            "<p><a class=\"btn\" href=\"/{key}/kb/articles/new?category={cid}\">{new_article}</a> \
             <a class=\"btn\" href=\"/{key}/kb/categories/{cid}/edit\">{edit}</a></p>",
            key = ctx.project.key,
            cid = category.id,
            new_article = i18n::t(&lang, "kb.new_article"),
            edit = i18n::t(&lang, "kb.edit_category"),
        )
    } else {
        String::new()
    };
    let desc = if category.description.trim().is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"wiki-body\">{}</div>",
            markdown::render_markdown(&category.description)
        )
    };
    let subcats = category_tree(&state, &ctx, &cats, &counts, Some(category.id));
    let subcats_html = if subcats.is_empty() {
        String::new()
    } else {
        format!("<h2>{}</h2>{}", i18n::t(&lang, "kb.subcategories"), subcats)
    };
    let articles_html = if articles.is_empty() {
        format!(
            "<div class=\"blankslate\"><p>{}</p></div>",
            i18n::t(&lang, "kb.category_articles_empty")
        )
    } else {
        let rows: String = articles
            .iter()
            .map(|a| article_row(&state, &ctx, a))
            .collect();
        format!("<ul class=\"list\">{}</ul>", rows)
    };
    let delete_zone = if write {
        format!(
            "<div class=\"danger-zone\"><h2>{heading}</h2><p>{note}</p>\
             <form method=\"post\" action=\"/{key}/kb/categories/{cid}/delete\">{csrf}\
             <p><button type=\"submit\" class=\"btn-danger\">{delete}</button></p></form></div>",
            heading = i18n::t(&lang, "kb.delete_category"),
            note = i18n::t(&lang, "kb.delete_category_note"),
            key = ctx.project.key,
            cid = category.id,
            csrf = csrf_field(&ctx.csrf),
            delete = i18n::t(&lang, "common.delete"),
        )
    } else {
        String::new()
    };

    let tabs = crate::web::project_tabs(&state, &lang, &ctx.project, &ctx.role, "kb");
    let body = format!(
        "{crumbs}{tabs}<h1>{name}</h1>{actions}{desc}{subcats_html}\
         <h2>{articles_heading}</h2>{articles_html}{delete_zone}",
        crumbs = kb_crumbs(&ctx, vec![(category.name.clone(), format!("/{}/kb/categories/{}", ctx.project.key, category.id))]),
        tabs = tabs,
        name = esc(&category.name),
        actions = actions,
        desc = desc,
        subcats_html = subcats_html,
        articles_heading = i18n::t(&lang, "kb.articles"),
        articles_html = articles_html,
        delete_zone = delete_zone,
    );
    kb_page(&ctx, &category.name, &body)
}

/// Submitted category form values.
struct CategoryForm {
    name: String,
    description: String,
    parent_id: Option<i64>,
}

fn category_form(
    ctx: &Ctx,
    tabs: &str,
    cats: &[KbCategory],
    action: &str,
    page_url: &str,
    values: &CategoryForm,
    errors: &[FormError],
    editing: Option<i64>,
    heading: &str,
) -> String {
    let lang = &ctx.user.locale;
    format!(
        "{crumbs}{tabs}<h1>{heading}</h1>{summary}\
         <form method=\"post\" action=\"{action}\" class=\"vform\">{csrf}\
         <p><label>{name_label}<br><input id=\"field-name\" name=\"name\" required value=\"{name}\"></label>{name_err}</p>\
         <p><label>{desc_label}<br><textarea id=\"field-description\" name=\"description\" rows=\"4\">{description}</textarea></label></p>\
         <p><label>{parent_label}<br><select id=\"field-parent_id\" name=\"parent_id\">\
         <option value=\"\">{none}</option>{options}</select></label>{parent_err}</p>\
         <p><button type=\"submit\" class=\"btn-primary\">{save}</button></p></form>",
        crumbs = kb_crumbs(ctx, vec![(heading.to_string(), page_url.to_string())]),
        tabs = tabs,
        heading = esc(heading),
        summary = error_summary(lang, errors),
        action = action,
        csrf = csrf_field(&ctx.csrf),
        name_label = i18n::t(lang, "kb.category_name"),
        name = esc(&values.name),
        name_err = field_error(errors, "name"),
        desc_label = i18n::t(lang, "kb.category_description"),
        description = esc(&values.description),
        parent_label = i18n::t(lang, "kb.category_parent"),
        none = i18n::t(lang, "kb.parent_none"),
        options = category_options(cats, values.parent_id, editing),
        parent_err = field_error(errors, "parent_id"),
        save = i18n::t(lang, "common.save"),
    )
}

fn parse_category_form(
    state: &AppState,
    ctx: &Ctx,
    form: &HashMap<String, String>,
    editing: Option<i64>,
) -> Result<CategoryForm, Vec<FormError>> {
    let lang = &ctx.user.locale;
    let name = field(form, "name").trim().to_string();
    let description = field(form, "description");
    let parent_raw = field(form, "parent_id");
    let parent_id: Option<i64> = if parent_raw.is_empty() {
        None
    } else {
        parent_raw.parse().ok()
    };
    let cats = {
        let conn = state.db.lock().unwrap();
        db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default()
    };
    let mut errors: Vec<FormError> = Vec::new();
    if name.is_empty() {
        errors.push(FormError::field(
            "name",
            i18n::t(lang, "kb.error.name_required").to_string(),
        ));
    } else if name.chars().count() > 100 {
        errors.push(FormError::field(
            "name",
            i18n::t(lang, "kb.error.name_too_long").to_string(),
        ));
    }
    if !name.is_empty()
        && cats
            .iter()
            .any(|c| c.parent_id == parent_id && c.name == name && Some(c.id) != editing)
    {
        errors.push(FormError::field(
            "name",
            i18n::t(lang, "kb.error.name_duplicate").to_string(),
        ));
    }
    if !parent_raw.is_empty() && parent_id.is_none() {
        errors.push(FormError::field(
            "parent_id",
            i18n::t(lang, "kb.error.category_invalid").to_string(),
        ));
    }
    if let Some(pid) = parent_id {
        match cats.iter().find(|c| c.id == pid) {
            None => errors.push(FormError::field(
                "parent_id",
                i18n::t(lang, "kb.error.category_invalid").to_string(),
            )),
            Some(_) => {
                if let Some(editing_id) = editing {
                    if would_cycle(&cats, editing_id, parent_id) {
                        errors.push(FormError::field(
                            "parent_id",
                            i18n::t(lang, "kb.error.parent_cycle").to_string(),
                        ));
                    }
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(CategoryForm {
            name,
            description,
            parent_id,
        })
    } else {
        Err(errors)
    }
}

pub async fn kb_category_new_form(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let lang = ctx.user.locale.clone();
    let cats = {
        let conn = state.db.lock().unwrap();
        db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default()
    };
    let values = CategoryForm {
        name: String::new(),
        description: String::new(),
        parent_id: None,
    };
    let heading = i18n::t(&lang, "kb.new_category").to_string();
    let action = format!("/{}/kb/categories", ctx.project.key);
    let page_url = format!("/{}/kb/categories/new", ctx.project.key);
    let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
    let body = category_form(&ctx, &tabs, &cats, &action, &page_url, &values, &[], None, &heading);
    kb_page(&ctx, &heading, &body)
}

pub async fn kb_category_create(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    if !futsunushi::csrf_valid(&req.headers, &field(&req.form(), "csrf_token")) {
        return web::forbidden();
    }
    let lang = ctx.user.locale.clone();
    let form = req.form();
    let cats = {
        let conn = state.db.lock().unwrap();
        db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default()
    };
    let heading = i18n::t(&lang, "kb.new_category").to_string();
    let action = format!("/{}/kb/categories", ctx.project.key);
    let page_url = format!("/{}/kb/categories/new", ctx.project.key);
    let values = match parse_category_form(&state, &ctx, &form, None) {
        Ok(v) => v,
        Err(errors) => {
            let submitted = CategoryForm {
                name: field(&form, "name"),
                description: field(&form, "description"),
                parent_id: field(&form, "parent_id").parse().ok(),
            };
            let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
            let body = category_form(&ctx, &tabs, &cats, &action, &page_url, &submitted, &errors, None, &heading);
            return kb_page_400(&ctx, &heading, &body);
        }
    };
    let result = {
        let conn = state.db.lock().unwrap();
        db::create_kb_category(
            &conn,
            ctx.project.id,
            &values.name,
            &values.description,
            values.parent_id,
            ctx.user.id,
        )
    };
    match result {
        Ok(id) => web::redirect(&format!("/{}/kb/categories/{}", ctx.project.key, id)),
        Err(_) => {
            let errors = vec![FormError::global(
                i18n::t(&lang, "kb.error.create_failed").to_string(),
            )];
            let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
            let body = category_form(&ctx, &tabs, &cats, &action, &page_url, &values, &errors, None, &heading);
            kb_page_400(&ctx, &heading, &body)
        }
    }
}

pub async fn kb_category_edit_form(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let category = match load_category(&state, &ctx, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let cats = {
        let conn = state.db.lock().unwrap();
        db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default()
    };
    let values = CategoryForm {
        name: category.name.clone(),
        description: category.description.clone(),
        parent_id: category.parent_id,
    };
    let heading = i18n::t(&lang, "kb.edit_category").to_string();
    let action = format!("/{}/kb/categories/{}/update", ctx.project.key, category.id);
    let page_url = format!("/{}/kb/categories/{}/edit", ctx.project.key, category.id);
    let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
    let body = category_form(&ctx, &tabs, &cats, &action, &page_url, &values, &[], Some(category.id), &heading);
    kb_page(&ctx, &heading, &body)
}

pub async fn kb_category_update(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    if !futsunushi::csrf_valid(&req.headers, &field(&req.form(), "csrf_token")) {
        return web::forbidden();
    }
    let category = match load_category(&state, &ctx, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let form = req.form();
    let cats = {
        let conn = state.db.lock().unwrap();
        db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default()
    };
    let heading = i18n::t(&lang, "kb.edit_category").to_string();
    let action = format!("/{}/kb/categories/{}/update", ctx.project.key, category.id);
    let page_url = format!("/{}/kb/categories/{}/edit", ctx.project.key, category.id);
    let values = match parse_category_form(&state, &ctx, &form, Some(category.id)) {
        Ok(v) => v,
        Err(errors) => {
            let submitted = CategoryForm {
                name: field(&form, "name"),
                description: field(&form, "description"),
                parent_id: field(&form, "parent_id").parse().ok(),
            };
            let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
            let body = category_form(
                &ctx,
                &tabs,
                &cats,
                &action,
                &page_url,
                &submitted,
                &errors,
                Some(category.id),
                &heading,
            );
            return kb_page_400(&ctx, &heading, &body);
        }
    };
    let result = {
        let conn = state.db.lock().unwrap();
        db::update_kb_category(
            &conn,
            category.id,
            &values.name,
            &values.description,
            values.parent_id,
        )
    };
    match result {
        Ok(()) => web::redirect(&format!("/{}/kb/categories/{}", ctx.project.key, category.id)),
        Err(_) => {
            let errors = vec![FormError::global(
                i18n::t(&lang, "kb.error.update_failed").to_string(),
            )];
            let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
            let body = category_form(&ctx, &tabs, &cats, &action, &page_url, &values, &errors, Some(category.id), &heading);
            kb_page_400(&ctx, &heading, &body)
        }
    }
}

pub async fn kb_category_delete(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    if !futsunushi::csrf_valid(&req.headers, &field(&req.form(), "csrf_token")) {
        return web::forbidden();
    }
    let category = match load_category(&state, &ctx, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    {
        let conn = state.db.lock().unwrap();
        let _ = db::delete_kb_category(&conn, category.id);
    }
    web::redirect(&format!("/{}/kb", ctx.project.key))
}

// ---------- articles ----------

/// Submitted article form values.
struct ArticleForm {
    title: String,
    body: String,
    comment: String,
    category_id: Option<i64>,
}

fn article_form(
    ctx: &Ctx,
    tabs: &str,
    cats: &[KbCategory],
    action: &str,
    page_url: &str,
    values: &ArticleForm,
    errors: &[FormError],
    heading: &str,
) -> String {
    let lang = &ctx.user.locale;
    format!(
        "{crumbs}{tabs}<h1>{heading}</h1>{summary}\
         <form method=\"post\" action=\"{action}\" class=\"vform\">{csrf}\
         <p><label>{title_label}<br><input id=\"field-title\" name=\"title\" required value=\"{title}\"></label>{title_err}</p>\
         <p><label>{category_label}<br><select id=\"field-category_id\" name=\"category_id\">\
         <option value=\"\">{none}</option>{options}</select></label>{category_err}</p>\
         <p><label>{body_label}<br><textarea id=\"field-body\" name=\"body\" rows=\"16\">{body}</textarea></label></p>\
         <p><label>{comment_label}<br><input id=\"field-comment\" name=\"comment\" value=\"{comment}\"></label></p>\
         <p><button type=\"submit\" class=\"btn-primary\">{save}</button></p></form>",
        crumbs = kb_crumbs(ctx, vec![(heading.to_string(), page_url.to_string())]),
        tabs = tabs,
        heading = esc(heading),
        summary = error_summary(lang, errors),
        action = action,
        csrf = csrf_field(&ctx.csrf),
        title_label = i18n::t(lang, "kb.article_title"),
        title = esc(&values.title),
        title_err = field_error(errors, "title"),
        category_label = i18n::t(lang, "kb.article_category"),
        none = i18n::t(lang, "kb.uncategorized"),
        options = category_options(cats, values.category_id, None),
        category_err = field_error(errors, "category_id"),
        body_label = i18n::t(lang, "kb.article_body"),
        body = esc(&values.body),
        comment_label = i18n::t(lang, "wiki.form.comment"),
        comment = esc(&values.comment),
        save = i18n::t(lang, "common.save"),
    )
}

fn parse_article_form(
    state: &AppState,
    ctx: &Ctx,
    form: &HashMap<String, String>,
    editing: Option<i64>,
) -> Result<ArticleForm, Vec<FormError>> {
    let lang = &ctx.user.locale;
    let title = field(form, "title").trim().to_string();
    let body = field(form, "body");
    let comment = field(form, "comment");
    let category_raw = field(form, "category_id");
    let category_id: Option<i64> = if category_raw.is_empty() {
        None
    } else {
        category_raw.parse().ok()
    };
    let mut errors: Vec<FormError> = Vec::new();
    if title.is_empty() {
        errors.push(FormError::field(
            "title",
            i18n::t(lang, "kb.error.title_required").to_string(),
        ));
    } else if title.chars().count() > 200 {
        errors.push(FormError::field(
            "title",
            i18n::t(lang, "kb.error.title_too_long").to_string(),
        ));
    }
    if !title.is_empty() {
        let conn = state.db.lock().unwrap();
        if let Ok(Some(existing)) = db::kb_article_by_title(&conn, ctx.project.id, &title) {
            if Some(existing.id) != editing {
                errors.push(FormError::field(
                    "title",
                    i18n::t(lang, "kb.error.title_duplicate").to_string(),
                ));
            }
        }
        drop(conn);
    }
    if !category_raw.is_empty() {
        let valid = match category_id {
            Some(cid) => {
                let conn = state.db.lock().unwrap();
                db::kb_category_by_id(&conn, cid)
                    .ok()
                    .flatten()
                    .map(|c| c.project_id == ctx.project.id)
                    .unwrap_or(false)
            }
            None => false,
        };
        if !valid {
            errors.push(FormError::field(
                "category_id",
                i18n::t(lang, "kb.error.category_invalid").to_string(),
            ));
        }
    }
    if errors.is_empty() {
        Ok(ArticleForm {
            title,
            body,
            comment,
            category_id,
        })
    } else {
        Err(errors)
    }
}

fn submitted_article(form: &HashMap<String, String>) -> ArticleForm {
    ArticleForm {
        title: field(form, "title"),
        body: field(form, "body"),
        comment: field(form, "comment"),
        category_id: field(form, "category_id").parse().ok(),
    }
}

pub async fn kb_article_new_form(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let lang = ctx.user.locale.clone();
    let cats = {
        let conn = state.db.lock().unwrap();
        db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default()
    };
    // Arriving from a category page preselects that category.
    let preset: Option<i64> = req
        .query_get("category")
        .and_then(|v| v.parse().ok())
        .filter(|id| cats.iter().any(|c| c.id == *id));
    let values = ArticleForm {
        title: String::new(),
        body: String::new(),
        comment: String::new(),
        category_id: preset,
    };
    let heading = i18n::t(&lang, "kb.new_article").to_string();
    let action = format!("/{}/kb/articles", ctx.project.key);
    let page_url = format!("/{}/kb/articles/new", ctx.project.key);
    let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
    let body = article_form(&ctx, &tabs, &cats, &action, &page_url, &values, &[], &heading);
    kb_page(&ctx, &heading, &body)
}

pub async fn kb_article_create(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    if !futsunushi::csrf_valid(&req.headers, &field(&req.form(), "csrf_token")) {
        return web::forbidden();
    }
    let lang = ctx.user.locale.clone();
    let form = req.form();
    let cats = {
        let conn = state.db.lock().unwrap();
        db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default()
    };
    let heading = i18n::t(&lang, "kb.new_article").to_string();
    let action = format!("/{}/kb/articles", ctx.project.key);
    let page_url = format!("/{}/kb/articles/new", ctx.project.key);
    let values = match parse_article_form(&state, &ctx, &form, None) {
        Ok(v) => v,
        Err(errors) => {
            let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
            let body = article_form(&ctx, &tabs, &cats, &action, &page_url, &submitted_article(&form), &errors, &heading);
            return kb_page_400(&ctx, &heading, &body);
        }
    };
    let result = {
        let conn = state.db.lock().unwrap();
        db::create_kb_article(
            &conn,
            ctx.project.id,
            values.category_id,
            &values.title,
            &values.body,
            ctx.user.id,
            &values.comment,
        )
    };
    match result {
        Ok(id) => web::redirect(&format!("/{}/kb/articles/{}", ctx.project.key, id)),
        Err(_) => {
            let errors = vec![FormError::global(
                i18n::t(&lang, "kb.error.create_failed").to_string(),
            )];
            let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
            let body = article_form(&ctx, &tabs, &cats, &action, &page_url, &values, &errors, &heading);
            kb_page_400(&ctx, &heading, &body)
        }
    }
}

pub async fn kb_article_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let article = match load_article(&state, &ctx, &req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let (body_md, category) = {
        let conn = state.db.lock().unwrap();
        let body = db::kb_current_body(&conn, article.id).ok().flatten().unwrap_or_default();
        let category = article
            .category_id
            .and_then(|cid| db::kb_category_by_id(&conn, cid).ok().flatten());
        (body, category)
    };
    let category_html = match &category {
        Some(c) => format!(
            "<a href=\"/{key}/kb/categories/{cid}\">{name}</a>",
            key = ctx.project.key,
            cid = c.id,
            name = esc(&c.name)
        ),
        None => esc(&i18n::t(&lang, "kb.uncategorized")),
    };
    let actions = if can_write(&ctx.role) {
        format!(
            " · <a href=\"/{key}/kb/articles/{id}/edit\">{edit}</a>",
            key = ctx.project.key,
            id = article.id,
            edit = i18n::t(&lang, "common.edit")
        )
    } else {
        String::new()
    };
    let rendered = markdown::render_markdown_page(&body_md, &build_link_ctx(&state, &ctx.project));
    let tabs = crate::web::project_tabs(&state, &lang, &ctx.project, &ctx.role, "kb");
    let body = format!(
        "{crumbs}{tabs}<h1>{title}</h1>\
         <p class=\"meta\">{category_label}: {category} · {version} · {updated} · \
         <a href=\"/{key}/kb/articles/{id}/history\">{history}</a>{actions}</p>\
         <div class=\"wiki-body\">{rendered}</div>",
        crumbs = kb_crumbs(&ctx, vec![(article.title.clone(), format!("/{}/kb/articles/{}", ctx.project.key, article.id))]),
        tabs = tabs,
        title = esc(&article.title),
        category_label = i18n::t(&lang, "kb.article_category"),
        category = category_html,
        version = esc(&i18n::tf(
            &lang,
            "kb.version_label",
            &[("version", &article.current_version.to_string())]
        )),
        updated = esc(&i18n::tf(
            &lang,
            "kb.updated_meta",
            &[
                ("author", &user_name(&state, article.author_id)),
                ("date", &fmt_ts(article.updated_at)),
            ]
        )),
        key = ctx.project.key,
        id = article.id,
        history = i18n::t(&lang, "wiki.history"),
        actions = actions,
        rendered = rendered,
    );
    kb_page(&ctx, &article.title, &body)
}

pub async fn kb_article_edit_form(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    let article = match load_article(&state, &ctx, &req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let (cats, current_body) = {
        let conn = state.db.lock().unwrap();
        (
            db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default(),
            db::kb_current_body(&conn, article.id).ok().flatten().unwrap_or_default(),
        )
    };
    let values = ArticleForm {
        title: article.title.clone(),
        body: current_body,
        comment: String::new(),
        category_id: article.category_id,
    };
    let heading = i18n::t(&lang, "kb.edit_article").to_string();
    let action = format!("/{}/kb/articles/{}/update", ctx.project.key, article.id);
    let page_url = format!("/{}/kb/articles/{}/edit", ctx.project.key, article.id);
    let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
    let body = article_form(&ctx, &tabs, &cats, &action, &page_url, &values, &[], &heading);
    kb_page(&ctx, &heading, &body)
}

pub async fn kb_article_update(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    if !futsunushi::csrf_valid(&req.headers, &field(&req.form(), "csrf_token")) {
        return web::forbidden();
    }
    let article = match load_article(&state, &ctx, &req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let form = req.form();
    let cats = {
        let conn = state.db.lock().unwrap();
        db::list_kb_categories(&conn, ctx.project.id).unwrap_or_default()
    };
    let heading = i18n::t(&lang, "kb.edit_article").to_string();
    let action = format!("/{}/kb/articles/{}/update", ctx.project.key, article.id);
    let page_url = format!("/{}/kb/articles/{}/edit", ctx.project.key, article.id);
    let values = match parse_article_form(&state, &ctx, &form, Some(article.id)) {
        Ok(v) => v,
        Err(errors) => {
            let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
            let body = article_form(&ctx, &tabs, &cats, &action, &page_url, &submitted_article(&form), &errors, &heading);
            return kb_page_400(&ctx, &heading, &body);
        }
    };
    let result = {
        let conn = state.db.lock().unwrap();
        db::update_kb_article(
            &conn,
            article.id,
            values.category_id,
            &values.title,
            &values.body,
            ctx.user.id,
            &values.comment,
        )
    };
    match result {
        Ok(_) => web::redirect(&format!("/{}/kb/articles/{}", ctx.project.key, article.id)),
        Err(_) => {
            let errors = vec![FormError::global(
                i18n::t(&lang, "kb.error.update_failed").to_string(),
            )];
            let tabs = crate::web::project_tabs(&state, &ctx.user.locale, &ctx.project, &ctx.role, "kb");
            let body = article_form(&ctx, &tabs, &cats, &action, &page_url, &values, &errors, &heading);
            kb_page_400(&ctx, &heading, &body)
        }
    }
}

pub async fn kb_article_history(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let article = match load_article(&state, &ctx, &req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let lang = ctx.user.locale.clone();
    let versions = {
        let conn = state.db.lock().unwrap();
        db::list_kb_article_versions(&conn, article.id).unwrap_or_default()
    };
    let write = can_write(&ctx.role);
    let mut rows = String::new();
    for v in &versions {
        let rollback = if write && v.version != article.current_version {
            format!(
                " <form method=\"post\" action=\"/{key}/kb/articles/{id}/rollback\" class=\"inline-form\">{csrf}\
                 <input type=\"hidden\" name=\"version\" value=\"{ver}\">\
                 <button type=\"submit\">{label}</button></form>",
                key = ctx.project.key,
                id = article.id,
                csrf = csrf_field(&ctx.csrf),
                ver = v.version,
                label = i18n::t(&lang, "wiki.rollback"),
            )
        } else {
            String::new()
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"/{key}/kb/articles/{id}/v/{ver}\">v{ver}</a></td>\
             <td>{author}</td><td>{date}</td><td>{comment}</td><td>{rollback}</td></tr>",
            key = ctx.project.key,
            id = article.id,
            ver = v.version,
            author = esc(&user_name(&state, v.author_id)),
            date = esc(&fmt_ts(v.created_at)),
            comment = esc(&v.comment),
            rollback = rollback,
        ));
    }
    let tabs = crate::web::project_tabs(&state, &lang, &ctx.project, &ctx.role, "kb");
    let body = format!(
        "{crumbs}{tabs}<h1>{heading}</h1>\
         <p><a href=\"/{key}/kb/articles/{id}\">{back}</a></p>\
         <div class=\"tbl-wrap\"><table class=\"list\"><tr><th>{version}</th><th>{author}</th><th>{date}</th><th>{comment}</th><th></th></tr>{rows}</table></div>",
        crumbs = kb_crumbs(&ctx, vec![
            (article.title.clone(), format!("/{}/kb/articles/{}", ctx.project.key, article.id)),
            (i18n::t(&lang, "wiki.history").to_string(), format!("/{}/kb/articles/{}/history", ctx.project.key, article.id)),
        ]),
        heading = esc(&i18n::tf(&lang, "kb.history_heading", &[("title", &article.title)])),
        key = ctx.project.key,
        id = article.id,
        back = i18n::t(&lang, "kb.back_to_article"),
        version = i18n::t(&lang, "wiki.col.version"),
        author = i18n::t(&lang, "wiki.col.editor"),
        date = i18n::t(&lang, "commits.col.date"),
        comment = i18n::t(&lang, "common.comment"),
        rows = rows,
        tabs = tabs
    );
    let title = i18n::tf(&lang, "kb.history_heading", &[("title", &article.title)]).to_string();
    kb_page(&ctx, &title, &body)
}

pub async fn kb_article_version_page(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let article = match load_article(&state, &ctx, &req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let version: i64 = match req.param("version").unwrap_or("").parse() {
        Ok(v) => v,
        Err(_) => return web::not_found(),
    };
    let lang = ctx.user.locale.clone();
    let ver = {
        let conn = state.db.lock().unwrap();
        db::kb_article_version(&conn, article.id, version).ok().flatten()
    };
    let ver = match ver {
        Some(v) => v,
        None => return web::not_found(),
    };
    let rendered = markdown::render_markdown_page(&ver.body, &build_link_ctx(&state, &ctx.project));
    let rollback = if can_write(&ctx.role) && version != article.current_version {
        format!(
            "<form method=\"post\" action=\"/{key}/kb/articles/{id}/rollback\">{csrf}\
             <input type=\"hidden\" name=\"version\" value=\"{ver}\">\
             <p><button type=\"submit\">{label}</button></p></form>",
            key = ctx.project.key,
            id = article.id,
            csrf = csrf_field(&ctx.csrf),
            ver = version,
            label = i18n::t(&lang, "wiki.rollback"),
        )
    } else {
        String::new()
    };
    let tabs = crate::web::project_tabs(&state, &lang, &ctx.project, &ctx.role, "kb");
    let body = format!(
        "{crumbs}{tabs}<h1>{title}</h1>\
         <p class=\"notice\">{notice}</p>{rollback}\
         <div class=\"wiki-body\">{rendered}</div>",
        crumbs = kb_crumbs(&ctx, vec![
            (article.title.clone(), format!("/{}/kb/articles/{}", ctx.project.key, article.id)),
            (format!("v{}", version), format!("/{}/kb/articles/{}/v/{}", ctx.project.key, article.id, version)),
        ]),
        title = esc(&article.title),
        notice = esc(&i18n::tf(
            &lang,
            "kb.version_notice",
            &[
                ("version", &version.to_string()),
                ("author", &user_name(&state, ver.author_id)),
                ("date", &fmt_ts(ver.created_at)),
            ]
        )),
        rollback = rollback,
        rendered = rendered,
        tabs = tabs
    );
    kb_page(&ctx, &article.title, &body)
}

pub async fn kb_article_rollback(state: AppState, req: Request) -> Response {
    let ctx = match load(&state, &req) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if !can_write(&ctx.role) {
        return web::forbidden();
    }
    if !futsunushi::csrf_valid(&req.headers, &field(&req.form(), "csrf_token")) {
        return web::forbidden();
    }
    let article = match load_article(&state, &ctx, &req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let version: i64 = field(&req.form(), "version").parse().unwrap_or(0);
    let lang = ctx.user.locale.clone();
    let old = {
        let conn = state.db.lock().unwrap();
        db::kb_article_version(&conn, article.id, version).ok().flatten()
    };
    if let Some(old) = old {
        let comment = i18n::tf(
            &lang,
            "kb.rollback_comment",
            &[("version", &version.to_string())],
        )
        .to_string();
        let conn = state.db.lock().unwrap();
        let _ = db::update_kb_article(
            &conn,
            article.id,
            article.category_id,
            &article.title,
            &old.body,
            ctx.user.id,
            &comment,
        );
    }
    web::redirect(&format!("/{}/kb/articles/{}", ctx.project.key, article.id))
}
