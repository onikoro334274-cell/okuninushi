--
-- PostgreSQL database dump
--

SET statement_timeout = 0;
SET client_encoding = 'UTF8';
SELECT pg_catalog.set_config('search_path', '', false);

--
-- Name: users; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.users (
    id integer NOT NULL,
    name character varying(100) NOT NULL,
    bio text,
    age smallint,
    balance numeric(12,2) DEFAULT 0,
    active boolean DEFAULT true,
    created_at timestamp with time zone,
    updated_at timestamp without time zone,
    birthday date,
    prefs jsonb,
    avatar bytea,
    tags text[],
    score double precision,
    uid uuid,
    mood mood_enum
);

CREATE INDEX users_name_idx ON public.users USING btree (name);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);

--
-- Data for Name: users; Type: TABLE DATA; Schema: public; Owner: -
--

COPY public.users (id, name, bio, age, balance, active, created_at, updated_at, birthday, prefs, avatar, tags, score, uid, mood) FROM stdin;
1	Alice	Line one\nLine two	30	1234.50	t	2024-01-15 10:30:00+09	2024-01-15 10:30:00	1990-05-20	{"theme": "dark"}	\\x89504e47	{reading,coding}	98.5	550e8400-e29b-41d4-a716-446655440000	happy
2	Bob	\N	\N	-0.01	f	2023-12-31 23:59:59+00	2024-01-01 00:00:00	\N	[1, 2, 3]	\N	{}	\N	\N	\N
\.

--
-- Name: posts; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.posts (
    id bigint NOT NULL,
    user_id integer,
    title text NOT NULL,
    published_on date,
    note text
);

INSERT INTO public.posts (note, id, title, user_id, published_on) VALUES ('it''s fine', 10, 'Hello', 1, '2024-02-29'::date);
INSERT INTO public.posts VALUES (11, 2, E'First line\nSecond line', '2024-01-01', NULL);
INSERT INTO public.posts VALUES (12, 1, 'Third', '2024-01-02', 'plain');

--
-- PostgreSQL database dump complete
--
