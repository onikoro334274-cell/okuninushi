-- PostgreSQL database dump (fixture)
CREATE TABLE public.projects (id integer, name character varying, identifier character varying);
CREATE TABLE public.users (id integer, login character varying, firstname character varying, lastname character varying);
CREATE TABLE public.kb_categories (id integer, title character varying, description text, parent_id integer, project_id integer, lft integer, rgt integer, created_at timestamp, updated_at timestamp);
CREATE TABLE public.kb_articles (id integer, category_id integer, project_id integer, title character varying, summary text, content text, author_id integer, updater_id integer, version integer, version_comments character varying, comments_count integer, created_at timestamp, updated_at timestamp);
CREATE TABLE public.kb_article_versions (id integer, kb_article_id integer, version integer, title character varying, summary text, content text, author_id integer, updater_id integer, comments character varying, created_at timestamp, updated_at timestamp);
CREATE TABLE public.tags (id integer, name character varying, taggings_count integer);
CREATE TABLE public.taggings (id integer, tag_id integer, taggable_id integer, taggable_type character varying, tagger_id integer, context character varying, created_at timestamp);
CREATE TABLE public.wt_ticket_relays (id integer, issue_id integer, relay_issue_id integer, dsp_pos integer);
CREATE TABLE public.wt_daily_memos (id integer, user_id integer, day date, memo text);
CREATE TABLE public.wt_holidays (id integer, user_id integer, day date, deleted_on timestamp, deleted_by integer);
CREATE TABLE public.user_issue_months (id integer, user_id integer, issue_id integer, year_month integer, dsp_pos integer);
CREATE TABLE public.wt_project_orders (id integer, uid integer, project_id integer, dsp_pos integer);
CREATE TABLE public.wt_member_orders (id integer, project_id integer, user_id integer, dsp_pos integer);

COPY public.projects (id, name, identifier) FROM stdin;
5	Demo	demo
\.
COPY public.users (id, login, firstname, lastname) FROM stdin;
3	carol	Carol	C
4	dave	Dave	D
\.
COPY public.kb_categories (id, title, description, parent_id, project_id, lft, rgt, created_at, updated_at) FROM stdin;
1	Guides	How-to articles	\N	5	1	4	2024-01-01 09:00:00	2024-01-01 09:00:00
2	Install	Install guides	1	5	2	3	2024-01-02 09:00:00	2024-01-02 09:00:00
\.
COPY public.kb_articles (id, category_id, project_id, title, summary, content, author_id, updater_id, version, version_comments, comments_count, created_at, updated_at) FROM stdin;
10	2	5	How to install	Install summary	Full install body.	3	4	2	Second version	0	2024-03-01 09:00:00	2024-03-05 09:00:00
11	2	\N	Orphan project article		Body of orphan.	3	3	1		0	2024-03-02 09:00:00	2024-03-02 09:00:00
\.
COPY public.kb_article_versions (id, kb_article_id, version, title, summary, content, author_id, updater_id, comments, created_at, updated_at) FROM stdin;
1	10	1	How to install (draft)	Install summary	Old body.	3	3		2024-03-01 09:00:00	2024-03-01 09:00:00
2	10	2	How to install	Install summary	Full install body.	3	4	Second version	2024-03-05 09:00:00	2024-03-05 09:00:00
\.
COPY public.tags (id, name, taggings_count) FROM stdin;
1	guide	1
2	setup	1
\.
COPY public.taggings (id, tag_id, taggable_id, taggable_type, tagger_id, context, created_at) FROM stdin;
1	1	10	KbArticle	\N	tags	2024-03-01 09:00:00
2	2	10	KbArticle	\N	tags	2024-03-01 09:00:00
\.
COPY public.wt_ticket_relays (id, issue_id, relay_issue_id, dsp_pos) FROM stdin;
1	11	12	1
\.
COPY public.wt_daily_memos (id, user_id, day, memo) FROM stdin;
1	4	2024-02-01	Worked on the installer
\.
COPY public.wt_holidays (id, user_id, day, deleted_on, deleted_by) FROM stdin;
1	4	2024-02-03	\N	\N
\.
COPY public.user_issue_months (id, user_id, issue_id, year_month, dsp_pos) FROM stdin;
1	4	11	202402	1
\.
