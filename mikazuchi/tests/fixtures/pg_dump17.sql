--
-- PostgreSQL database dump
--

\restrict 8kQ2exampleKEYforRegressionFixtureOnly0123456789

--
-- Name: items; Type: TABLE; Schema: public; Owner: -
--

SET statement_timeout = 0;
SET client_encoding = 'UTF8';
SELECT pg_catalog.set_config('search_path', '', false);

CREATE TABLE public.items (
    id integer NOT NULL,
    label text,
    price numeric(10,2),
    created_at timestamp with time zone
);

CREATE TABLE public.tags (
    id bigint NOT NULL,
    item_id integer,
    tag character varying(50)
);

--
-- Data for Name: items; Type: TABLE DATA; Schema: public; Owner: -
--

COPY public.items (id, label, price, created_at) FROM stdin;
1	りんご	120.50	2024-03-01 09:00:00+09
2	みかん	\N	2024-03-02 10:00:00+09
\.

--
-- Data for Name: tags; Type: TABLE DATA; Schema: public; Owner: -
--

COPY public.tags (id, item_id, tag) FROM stdin;
10	1	果物
11	1	セール
12	2	果物
\.

--
-- Name: items_id_seq; Type: SEQUENCE SET; Schema: public; Owner: -
--

SELECT pg_catalog.setval('public.items_id_seq', 2, true);

\unrestrict 8kQ2exampleKEYforRegressionFixtureOnly0123456789

--
-- PostgreSQL database dump complete
--
